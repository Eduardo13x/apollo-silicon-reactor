//! Bounded, privacy-preserving survival learning.
//!
//! This module is intentionally pure: callers normalize signals, supply
//! monotonic time, and route any resulting advice through Apollo's existing
//! decision and actuation gates. It never reads sensors, persists files, or
//! executes actions.

use std::cmp::Ordering;
use std::collections::VecDeque;

use serde::{Deserialize, Serialize};

use crate::engine::credit_assignment::AttributionConfidence;
use crate::engine::decision_ledger::{DecisionId, SurvivalSupportTag};
use crate::engine::evidence::{EvidenceCandidate, EvidenceId};
use crate::engine::exploration_scheduler::ActionClass;
use crate::engine::installation_identity::InstallationId;
use crate::engine::telemetry_medallion::{ActuatorFamily, EvidenceProvenance};
use crate::engine::world_state::{WorldIdentity, WorldStateSnapshot};

pub const SURVIVAL_SCHEMA_VERSION: u16 = 3;
pub const PREHISTORY_MS: u64 = 60_000;
pub const RECOVERY_MS: u64 = 30_000;
pub const INCIDENT_TIMEOUT_MS: u64 = 15 * 60_000;
pub const MAX_FRAMES: usize = 256;
pub const MAX_EPISODES: usize = 64;
pub const MAX_STRATEGIES: usize = 32;
pub const MAX_DECISIONS_PER_EPISODE: usize = 128;
pub const MAX_CANDIDATES: usize = 32;
pub const SIMULATION_BEAM_WIDTH: usize = 8;
pub const SIMULATION_HORIZON: usize = 4;
pub const MAX_SIMULATION_RESULT_AGE_REVISIONS: u64 = 2;
pub const MAX_PERSISTED_STATE_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_SURVIVAL_MODEL_ADVICE_BYTES: usize = 4 * 1024;
pub const MAX_SURVIVAL_MODEL_ACTION_SLOTS: usize = 6;
pub const MAX_SURVIVAL_COMPONENT_EVIDENCE: usize = 16;
pub const MAX_PENDING_SURVIVAL_EVIDENCE: usize = 32;
pub const MAX_PAIR_GOLD_TERMINALS: usize = 128;
pub const MAX_SURVIVAL_EVIDENCE_CAPACITY_REJECTIONS: usize = 64;
pub const SURVIVAL_CONTEXT_SCHEMA_VERSION: u16 = 1;
pub const HEALTHY_CYCLES_REQUIRED: u64 = 500;
pub const HEALTHY_DURATION_MS: u64 = 15 * 60_000;
pub const HEALTHY_P95_LIMIT_MS: f32 = 75.0;
pub const MAX_P95_REGRESSION_RATIO: f32 = 1.10;
pub const SURVIVAL_MODEL_SOURCE_WORLD: u16 = 1 << 0;
pub const SURVIVAL_MODEL_SOURCE_CAUSAL: u16 = 1 << 1;
pub const SURVIVAL_MODEL_SOURCE_GPU: u16 = 1 << 2;
pub const SURVIVAL_MODEL_SOURCE_MPC: u16 = 1 << 3;
pub const SURVIVAL_MODEL_SOURCE_MARKOV: u16 = 1 << 4;
pub const SURVIVAL_MODEL_SOURCE_NARS: u16 = 1 << 5;
pub const SURVIVAL_MODEL_SOURCE_ALL: u16 = SURVIVAL_MODEL_SOURCE_WORLD
    | SURVIVAL_MODEL_SOURCE_CAUSAL
    | SURVIVAL_MODEL_SOURCE_GPU
    | SURVIVAL_MODEL_SOURCE_MPC
    | SURVIVAL_MODEL_SOURCE_MARKOV
    | SURVIVAL_MODEL_SOURCE_NARS;
const MODEL_QUANTUM_MAX: u16 = 10_000;
const MODEL_WORLD_MATURE_QUALITY_Q: u16 = 8_000;
const MODEL_NARS_HIGH_DRIFT_Q: u16 = 7_000;
const SURVIVAL_MIN_RECOVERY_GAIN_BPS: u16 = 500;
const SURVIVAL_MAX_PEAK_REGRESSION_BPS: i16 = 500;

/// How many world revisions a closed scar may lag behind the cycle that grants
/// its simulation permit.
///
/// Two: the scheduler decides on the cycle after closure, and a permit that is
/// delayed one further cycle is still describing the same machine. Beyond that
/// the snapshot is stale enough that a simulation built on it would answer a
/// question about a world that has moved on.
pub const SURVIVAL_PERMIT_FRESHNESS_REVISIONS: u64 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum IncidentKind {
    Memory,
    Stutter,
    Thermal,
    Gpu,
    Network,
    Media,
    HangProxy,
    Zombie,
    Energy,
    Composite,
}

impl IncidentKind {
    fn bit(self) -> u16 {
        match self {
            Self::Memory => 1 << 0,
            Self::Stutter => 1 << 1,
            Self::Thermal => 1 << 2,
            Self::Gpu => 1 << 3,
            Self::Network => 1 << 4,
            Self::Media => 1 << 5,
            Self::HangProxy => 1 << 6,
            Self::Zombie => 1 << 7,
            Self::Energy => 1 << 8,
            Self::Composite => 1 << 9,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IncidentSignal {
    pub kind: IncidentKind,
    pub severity: f32,
    pub confidence: f32,
    pub source_hash: u64,
    pub observed_mono_ms: u64,
}

impl IncidentSignal {
    pub fn new(
        kind: IncidentKind,
        severity: f32,
        confidence: f32,
        source_hash: u64,
        observed_mono_ms: u64,
    ) -> Result<Self, &'static str> {
        let signal = Self {
            kind,
            severity,
            confidence,
            source_hash,
            observed_mono_ms,
        };
        signal.validate()?;
        Ok(signal)
    }

    pub fn validate(&self) -> Result<(), &'static str> {
        if !self.severity.is_finite() || !(0.0..=1.0).contains(&self.severity) {
            return Err("incident severity must be finite and normalized");
        }
        if !self.confidence.is_finite() || !(0.0..=1.0).contains(&self.confidence) {
            return Err("incident confidence must be finite and normalized");
        }
        if self.source_hash == 0 {
            return Err("incident source hash is required");
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SurvivalLifecycle {
    Idle,
    Active,
    Recovering,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CensorReason {
    Timeout,
    Sleep,
    KillSwitch,
    CapabilityBoundary,
    SessionBoundary,
    DaemonBoundary,
    StaleIdentity,
    BackendFailure,
    Shutdown,
    RestoredActive,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum EpisodeClosure {
    Closed,
    Censored(CensorReason),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SurvivalReadiness {
    Shadow,
    Prearm,
}

impl Default for SurvivalReadiness {
    fn default() -> Self {
        Self::Shadow
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SurvivalBlocker {
    None,
    ShadowWarmup,
    ActiveIncident,
    Recovering,
    NoClosedEpisode,
    WorkerBusy,
    KillSwitch,
    Sleeping,
    StaleResult,
    HealthRegression,
}

impl Default for SurvivalBlocker {
    fn default() -> Self {
        Self::ShadowWarmup
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct SurvivalSourceAvailability {
    pub memory: bool,
    pub stutter: bool,
    pub thermal: bool,
    pub gpu: bool,
    pub media: bool,
    pub zombie: bool,
    pub hang: bool,
    pub network: bool,
    pub energy: bool,
}

/// Cumulative, numeric-only health counters supplied by the daemon. A value
/// is evidence of a safety regression only relative to the prior sample.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SurvivalHealthSnapshot {
    pub failures_total: u64,
    pub rollback_failures_total: u64,
    pub decision_event_drops_total: u64,
    pub protected_admissions_total: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DecisionDisposition {
    Applied,
    Blocked,
    Failed,
    NoOp,
    Reverted,
    Rejected,
    Vetoed,
    Expired,
    Settled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectedDecision {
    pub decision_id: DecisionId,
    pub disposition: DecisionDisposition,
    #[serde(default)]
    pub authority_eligible: bool,
    /// Legacy snapshots only recorded monotonic time. Cycle coordinates are
    /// the authoritative attribution domain for newly projected decisions.
    #[serde(default)]
    pub proposed_cycle: u64,
    #[serde(default)]
    pub observed_cycle: u64,
    #[serde(default)]
    pub observed_mono_ms: u64,
    /// Advisory Survival provenance. It never grants authority and is
    /// retained only when it matches the current context and action window.
    #[serde(default)]
    pub survival_support: Option<SurvivalSupportTag>,
}

/// Normalized, numeric-only outcome from an existing PairGold contract. This
/// is evidence for Survival only; it does not mint generic Gold or authorize
/// an action by itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SurvivalPairGoldObservation {
    pub pair_id: u128,
    pub origin_installation_id: u64,
    pub family: ActuatorFamily,
    pub action_class: ActionClass,
    pub treatment_decision_id: DecisionId,
    pub effect_micros: i64,
    pub effective: bool,
    pub harmful: bool,
    pub observed_cycle: u64,
}

impl Default for SurvivalPairGoldObservation {
    fn default() -> Self {
        Self {
            pair_id: 0,
            origin_installation_id: 0,
            family: ActuatorFamily::Coordinated,
            action_class: ActionClass::Natural,
            treatment_decision_id: DecisionId(0),
            effect_micros: 0,
            effective: false,
            harmful: false,
            observed_cycle: 0,
        }
    }
}

/// Persisted proof for one validated, single-component Survival recurrence.
/// Every field is numeric/categorical and bounded by the engine sanitizer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SurvivalComponentEvidence {
    pub strategy_id: u64,
    pub action_class: SafeActionClass,
    pub pair_id: u128,
    /// Digest of the Lab replication key. Zero is legacy/unknown and can never
    /// satisfy independent replication for promotion.
    #[serde(default)]
    pub replication_fingerprint: u128,
    pub treatment_decision_id: DecisionId,
    pub source_episode_id: u64,
    pub recurrence_episode_id: u64,
    pub effect_micros: i64,
    pub recovery_time_gain_bps: u16,
    pub severity_auc_gain_bps: u16,
    /// Positive is better. A small negative number is allowed only for the
    /// documented no-worse-than-five-percent peak guard.
    pub peak_gain_bps: i16,
    pub validated_cycle: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SurvivalEvidenceVerdictKind {
    Promote,
    Hold,
    Reject,
    Contradict,
}

/// C5's explicit answer for one Lab candidate. A verdict names the same
/// EvidenceId that entered Survival so downstream promotion never has to infer
/// which observation was validated.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SurvivalVerdict {
    pub evidence_id: EvidenceId,
    pub survives_restart: bool,
    pub survives_context_change: bool,
    pub repeated_success: bool,
    /// Number of distinct validated PairGold experiments that share the exact
    /// replication identity. Promotion requires at least two.
    #[serde(default)]
    pub independent_replications: u32,
    pub regression_detected: bool,
    pub confidence_delta: f64,
    pub verdict: SurvivalEvidenceVerdictKind,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SurvivalEvidenceDecision {
    pub candidate: EvidenceCandidate,
    pub verdict: SurvivalVerdict,
}

/// Durable C4 -> C5 handoff. The world identity is captured when the candidate
/// enters Survival; restart must preserve that identity rather than rebasing an
/// old observation onto the new world.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PendingSurvivalEvidence {
    pub candidate: EvidenceCandidate,
    pub identity: WorldIdentity,
    pub enqueued_cycle: u64,
    #[serde(skip)]
    restored: bool,
}

impl Default for SurvivalComponentEvidence {
    fn default() -> Self {
        Self {
            strategy_id: 0,
            action_class: SafeActionClass::InteractionQos,
            pair_id: 0,
            replication_fingerprint: 0,
            treatment_decision_id: DecisionId(0),
            source_episode_id: 0,
            recurrence_episode_id: 0,
            effect_micros: 0,
            recovery_time_gain_bps: 0,
            severity_auc_gain_bps: 0,
            peak_gain_bps: 0,
            validated_cycle: 0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SurvivalGoldJoinOutcome {
    Pending,
    Validated,
    Rejected,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IncidentFingerprint {
    pub kind: IncidentKind,
    pub workload_hash: u64,
    pub feature_digest_q: u16,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SurvivalFrame {
    #[serde(default)]
    pub capture_cycle: u64,
    pub monotonic_ms: u64,
    pub incident_mask: u16,
    pub peak_severity_q: u16,
    pub workload_hash: u64,
    pub feature_digest_q: u16,
}

/// What became of an episode's one simulation attempt.
///
/// Persisted so a restart does not re-offer work already answered. Without it
/// the reconstruction below would hand the same closed scar to the simulator on
/// every boot for as long as the episode is retained, and an episode with no
/// viable candidate would be retried forever.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum EpisodeSimulationOutcome {
    /// Never offered, or offered and cancelled before it produced an answer.
    #[default]
    Pending,
    /// A deterministic search produced a Bronze advisory strategy.
    StrategyGenerated,
    /// The search ran and found nothing worth advising. A real answer, and the
    /// reason this is not `Pending`: repeating it would burn the permit budget
    /// on a question already settled.
    NoViableCandidate,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SurvivalEpisode {
    pub id: u64,
    pub fingerprint: IncidentFingerprint,
    /// The world this scar closed under.
    ///
    /// Without it there is nothing to compare a permit against: re-selecting
    /// the episode stamped it with whatever the current cycle happened to be,
    /// so the authority check at permit time compared the current world to
    /// itself and passed by construction. `None` is a scar restored from
    /// before this field existed; it cannot prove its provenance, so it
    /// borrows the current one and the check stays as weak as it was, for
    /// those episodes only.
    #[serde(default)]
    pub closed_identity: Option<WorldIdentity>,
    #[serde(default)]
    pub capture_started_cycle: u64,
    #[serde(default)]
    pub incident_started_cycle: u64,
    #[serde(default)]
    pub last_observed_cycle: u64,
    #[serde(default)]
    pub closed_cycle: Option<u64>,
    /// Older checkpoint formats remain descriptive only after restore.
    #[serde(default)]
    pub authority_eligible: bool,
    /// See `EpisodeSimulationOutcome`. Defaults to `Pending`, so episodes
    /// written before this field existed are offered once and then settle.
    #[serde(default)]
    pub simulation_outcome: EpisodeSimulationOutcome,
    #[serde(default)]
    pub health_at_start: Option<SurvivalHealthSnapshot>,
    #[serde(default)]
    pub health_at_close: Option<SurvivalHealthSnapshot>,
    #[serde(default)]
    pub recovery_started_mono_ms: Option<u64>,
    #[serde(default)]
    pub relapse_count: u16,
    pub started_mono_ms: u64,
    pub closed_mono_ms: Option<u64>,
    pub peak_severity_q: u16,
    pub frames: Vec<SurvivalFrame>,
    pub decisions: Vec<ProjectedDecision>,
    /// Bounded numeric-only model context captured while this episode was
    /// active. It remains advisory evidence, never authority.
    #[serde(default)]
    pub model_advice: Option<SurvivalModelAdvice>,
    #[serde(default)]
    pub recovery_summary: Option<SurvivalRecoverySummary>,
    pub closure: Option<EpisodeClosure>,
}

/// A compact descriptive comparison for one completed recovery. It is
/// authoritative only when live cumulative health was present at both ends.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SurvivalRecoverySummary {
    pub authoritative: bool,
    pub time_to_stable_ms: u64,
    pub severity_auc_q_ms: u64,
    pub peak_severity_q: u16,
    pub relapse_count: u16,
    pub failures_delta: u64,
    pub rollback_failures_delta: u64,
    pub decision_event_drops_delta: u64,
    pub protected_admissions_delta: u64,
    pub closed_cleanly: bool,
}

impl SurvivalRecoverySummary {
    /// Builds a deterministic, descriptive recovery record. Prehistory is
    /// deliberately excluded: only frames at or after incident onset count.
    pub fn from_episode(episode: &SurvivalEpisode) -> Option<Self> {
        let closure = episode.closure?;
        let recovery_started_mono_ms = episode.recovery_started_mono_ms?;
        let closed_mono_ms = episode.closed_mono_ms?;
        let incident_frames: Vec<_> = episode
            .frames
            .iter()
            .filter(|frame| frame.capture_cycle >= episode.incident_started_cycle)
            .collect();
        if incident_frames.is_empty() {
            return None;
        }

        let severity_auc_q_ms = incident_frames
            .windows(2)
            .fold(0_u64, |area, frames| {
                let left = frames[0];
                let right = frames[1];
                let elapsed_ms = right.monotonic_ms.saturating_sub(left.monotonic_ms);
                area.saturating_add(u64::from(left.peak_severity_q).saturating_mul(elapsed_ms))
            })
            .saturating_add(
                incident_frames
                    .last()
                    .map(|last| {
                        u64::from(last.peak_severity_q).saturating_mul(
                            recovery_started_mono_ms.saturating_sub(last.monotonic_ms),
                        )
                    })
                    .unwrap_or(0),
            );
        let (health_deltas, health_monotonic) =
            match (episode.health_at_start, episode.health_at_close) {
                (Some(start), Some(close)) => (
                    SurvivalHealthSnapshot {
                        failures_total: close.failures_total.saturating_sub(start.failures_total),
                        rollback_failures_total: close
                            .rollback_failures_total
                            .saturating_sub(start.rollback_failures_total),
                        decision_event_drops_total: close
                            .decision_event_drops_total
                            .saturating_sub(start.decision_event_drops_total),
                        protected_admissions_total: close
                            .protected_admissions_total
                            .saturating_sub(start.protected_admissions_total),
                    },
                    close.failures_total >= start.failures_total
                        && close.rollback_failures_total >= start.rollback_failures_total
                        && close.decision_event_drops_total >= start.decision_event_drops_total
                        && close.protected_admissions_total >= start.protected_admissions_total,
                ),
                _ => (SurvivalHealthSnapshot::default(), false),
            };
        let authoritative = episode.authority_eligible
            && closure == EpisodeClosure::Closed
            && recovery_started_mono_ms >= episode.started_mono_ms
            && closed_mono_ms >= recovery_started_mono_ms
            && health_monotonic;
        let no_health_regression = health_deltas.failures_total == 0
            && health_deltas.rollback_failures_total == 0
            && health_deltas.decision_event_drops_total == 0
            && health_deltas.protected_admissions_total == 0;

        Some(Self {
            authoritative,
            time_to_stable_ms: recovery_started_mono_ms.saturating_sub(episode.started_mono_ms),
            severity_auc_q_ms,
            peak_severity_q: incident_frames
                .iter()
                .map(|frame| frame.peak_severity_q)
                .max()
                .unwrap_or(0),
            relapse_count: episode.relapse_count,
            failures_delta: health_deltas.failures_total,
            rollback_failures_delta: health_deltas.rollback_failures_total,
            decision_event_drops_delta: health_deltas.decision_event_drops_total,
            protected_admissions_delta: health_deltas.protected_admissions_total,
            closed_cleanly: authoritative && episode.relapse_count == 0 && no_health_regression,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SafeActionClass {
    CancelOptionalCompute,
    ReduceSpeculation,
    TuneBudget,
    InteractionQos,
    InteractiveIoRelease,
    TemporalBoost,
}

impl SafeActionClass {
    pub const ALL: [Self; MAX_SURVIVAL_MODEL_ACTION_SLOTS] = [
        Self::CancelOptionalCompute,
        Self::ReduceSpeculation,
        Self::TuneBudget,
        Self::InteractionQos,
        Self::InteractiveIoRelease,
        Self::TemporalBoost,
    ];

    fn index(self) -> usize {
        match self {
            Self::CancelOptionalCompute => 0,
            Self::ReduceSpeculation => 1,
            Self::TuneBudget => 2,
            Self::InteractionQos => 3,
            Self::InteractiveIoRelease => 4,
            Self::TemporalBoost => 5,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum StrategyTiming {
    Immediate,
    Onset,
    Recovery,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StrategyStep {
    pub action_class: SafeActionClass,
    /// The originating real actuator family where one exists. Scheduler-only
    /// steps intentionally remain `None`.
    #[serde(default)]
    pub original_family: Option<ActuatorFamily>,
    pub timing: StrategyTiming,
    pub intensity_q: u16,
    pub ttl_ms: u32,
}

impl StrategyStep {
    pub fn new(
        action_class: SafeActionClass,
        timing: StrategyTiming,
        intensity_q: u16,
        ttl_ms: u32,
    ) -> Self {
        Self {
            action_class,
            original_family: original_family_for(action_class),
            timing,
            intensity_q: intensity_q.min(10_000),
            ttl_ms: ttl_ms.clamp(100, 60_000),
        }
    }
}

/// Numeric-only model data for one fixed action slot. The slot index maps to
/// `SafeActionClass::ALL`, preventing a caller from relabeling evidence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct SurvivalModelActionAdvice {
    pub source_mask: u16,
    pub world_utility_q: i16,
    pub world_quality_q: u16,
    pub world_exact: bool,
    pub world_veto: bool,
    pub causal_confidence_q: u16,
    pub gpu_tiebreak_q: i8,
    pub mpc_compatibility_q: i8,
    pub markov_transition_q: u16,
}

impl SurvivalModelActionAdvice {
    fn sanitize(mut self, available_source_mask: u16) -> Self {
        self.source_mask &= available_source_mask & SURVIVAL_MODEL_SOURCE_ALL;
        self.world_utility_q = self.world_utility_q.clamp(-10_000, 10_000);
        self.world_quality_q = self.world_quality_q.min(MODEL_QUANTUM_MAX);
        self.causal_confidence_q = self.causal_confidence_q.min(MODEL_QUANTUM_MAX);
        self.gpu_tiebreak_q = self.gpu_tiebreak_q.clamp(-1, 1);
        self.mpc_compatibility_q = self.mpc_compatibility_q.clamp(-1, 1);
        self.markov_transition_q = self.markov_transition_q.min(MODEL_QUANTUM_MAX);
        self
    }
}

/// Bounded serializable advice from the existing model stack. It deliberately
/// contains no strings, collections, process identifiers, or action handles.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SurvivalModelAdvice {
    pub identity: WorldIdentity,
    pub generation: u64,
    pub episode_id: u64,
    pub captured_cycle: u64,
    pub captured_mono_ms: u64,
    pub peak_severity_q: u16,
    pub available_source_mask: u16,
    pub actions: [SurvivalModelActionAdvice; MAX_SURVIVAL_MODEL_ACTION_SLOTS],
    pub global_nars_drift_q: u16,
}

impl Default for SurvivalModelAdvice {
    fn default() -> Self {
        Self {
            identity: WorldIdentity::default(),
            generation: 0,
            episode_id: 0,
            captured_cycle: 0,
            captured_mono_ms: 0,
            peak_severity_q: 0,
            available_source_mask: 0,
            actions: [SurvivalModelActionAdvice::default(); MAX_SURVIVAL_MODEL_ACTION_SLOTS],
            global_nars_drift_q: 0,
        }
    }
}

impl SurvivalModelAdvice {
    pub fn action(&self, action_class: SafeActionClass) -> &SurvivalModelActionAdvice {
        &self.actions[action_class.index()]
    }

    pub fn action_mut(&mut self, action_class: SafeActionClass) -> &mut SurvivalModelActionAdvice {
        &mut self.actions[action_class.index()]
    }

    pub fn serialized_len(&self) -> usize {
        serde_json::to_vec(self).map_or(usize::MAX, |encoded| encoded.len())
    }

    pub fn digest(&self) -> u64 {
        model_advice_digest(self)
    }

    fn sanitize(mut self) -> Option<Self> {
        if self.generation == 0 || self.episode_id == 0 {
            return None;
        }
        self.peak_severity_q = self.peak_severity_q.min(MODEL_QUANTUM_MAX);
        self.available_source_mask &= SURVIVAL_MODEL_SOURCE_ALL;
        self.global_nars_drift_q = self.global_nars_drift_q.min(MODEL_QUANTUM_MAX);
        for action in &mut self.actions {
            *action = action.sanitize(self.available_source_mask);
        }
        (self.serialized_len() <= MAX_SURVIVAL_MODEL_ADVICE_BYTES).then_some(self)
    }
}

fn model_advice_digest(advice: &SurvivalModelAdvice) -> u64 {
    const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

    fn mix(hash: &mut u64, value: u64) {
        *hash ^= value;
        *hash = hash.wrapping_mul(FNV_PRIME);
    }

    let identity = advice.identity;
    let mut hash = FNV_OFFSET;
    for value in [
        identity.daemon_epoch,
        identity.revision,
        identity.workload_id,
        identity.capability_revision,
        identity.thermal_revision,
        identity.process_revision,
        identity.session_revision,
        u64::from(identity.kill_switch),
        u64::from(identity.sleeping),
        advice.generation,
        advice.episode_id,
        advice.captured_cycle,
        advice.captured_mono_ms,
        u64::from(advice.peak_severity_q),
        u64::from(advice.available_source_mask),
        u64::from(advice.global_nars_drift_q),
    ] {
        mix(&mut hash, value);
    }
    for action in advice.actions {
        for value in [
            u64::from(action.source_mask),
            action.world_utility_q as i64 as u64,
            u64::from(action.world_quality_q),
            u64::from(action.world_exact),
            u64::from(action.world_veto),
            u64::from(action.causal_confidence_q),
            action.gpu_tiebreak_q as i64 as u64,
            action.mpc_compatibility_q as i64 as u64,
            u64::from(action.markov_transition_q),
        ] {
            mix(&mut hash, value);
        }
    }
    hash
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SurvivalStrategy {
    pub id: u64,
    pub source_episode_ids: Vec<u64>,
    pub fingerprint: IncidentFingerprint,
    pub steps: Vec<StrategyStep>,
    pub predicted_outcome_q: i16,
    pub uncertainty_q: u16,
    #[serde(default = "default_coordinated_family")]
    pub family: ActuatorFamily,
    pub readiness: SurvivalReadiness,
    pub bronze_advisory: bool,
    /// Bounded local validation records. They preserve descriptive evidence
    /// but never change readiness, generic PairGold, AIS, or actuation.
    #[serde(default)]
    pub component_evidence: Vec<SurvivalComponentEvidence>,
    #[serde(default)]
    pub whole_strategy_gold: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SurvivalStrategyIntent {
    pub strategy_id: u64,
    pub generation: u64,
    pub identity: WorldIdentity,
    pub context_match_q: u16,
    /// A multi-source strategy remains useful as advice but cannot later
    /// claim a single-source causal Gold join.
    #[serde(default)]
    pub source_episode_id: Option<u64>,
    /// Assigned only after the current incident has actually started.
    #[serde(default)]
    pub recurrence_episode_id: u64,
    #[serde(default)]
    pub strategy_uncertainty_q: u16,
    pub permitted_steps: Vec<StrategyStep>,
    pub bronze_advisory: bool,
}

/// Identifies one unit of simulation work, so a result can be matched to the
/// job it belongs to before anything is spent on it.
///
/// The receive path used to take the in-flight permit first and ask questions
/// afterwards. A late result from a cancelled job would therefore consume the
/// permit belonging to a *newer* job — the old result was rejected as stale,
/// but the fresh permit had already been taken and closed as cancelled, and
/// the work it was granted for could never complete.
///
/// Episode and execution generation say *which* job; deadline and advice
/// digest say *which run of it*, so a re-submission after cancellation is a
/// different key from the run it replaced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SurvivalJobKey {
    pub episode_id: u64,
    pub generation: u64,
    pub deadline_mono_ms: u64,
    pub advice_digest: u64,
}

impl SurvivalJobKey {
    pub fn for_request(request: &SurvivalSimulationRequest) -> Self {
        Self {
            episode_id: request.episode.id,
            generation: request.generation,
            deadline_mono_ms: request.deadline_mono_ms,
            advice_digest: request.advice_digest,
        }
    }

    pub fn for_result(result: &SurvivalSimulationResult) -> Self {
        Self {
            episode_id: result.episode_id,
            generation: result.generation,
            deadline_mono_ms: result.deadline_mono_ms,
            advice_digest: result.advice_digest,
        }
    }
}

/// Data-only work handed to an optional off-cycle worker. The worker receives
/// no actuator, process, or sensor handle; it can only evaluate this bounded
/// snapshot with the deterministic CPU oracle below.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SurvivalSimulationRequest {
    pub identity: WorldIdentity,
    pub generation: u64,
    pub episode: SurvivalEpisode,
    pub captured_mono_ms: u64,
    pub deadline_mono_ms: u64,
    pub candidates: Vec<StrategyStep>,
    pub model_advice: Option<SurvivalModelAdvice>,
    pub advice_digest: u64,
    pub available_source_mask: u16,
}

/// A simulation result remains advisory data until the engine verifies that
/// it exactly corresponds to its in-flight request and accepts it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SurvivalSimulationResult {
    pub identity: WorldIdentity,
    pub generation: u64,
    pub episode_id: u64,
    pub captured_mono_ms: u64,
    pub deadline_mono_ms: u64,
    pub advice_digest: u64,
    pub available_source_mask: u16,
    pub consumed_source_mask: u16,
    pub decisive_source_mask: u16,
    pub steps: Vec<StrategyStep>,
    pub predicted_outcome_q: i16,
    pub uncertainty_q: u16,
    pub bronze_advisory: bool,
    pub explored_candidates: usize,
    pub beam_width: usize,
    pub horizon: usize,
    /// When the worker finished, as opposed to when the daemon loop got round
    /// to reading the channel.
    ///
    /// The budget check used the receive timestamp, so a search that finished
    /// in 20 ms against a 1000 ms deadline was thrown away because the loop
    /// was busy for another 500 ms. That is not the worker overrunning; it is
    /// the daemon being late, and charging one to the other is what made a
    /// loaded machine unable to learn precisely when it had most to learn from.
    ///
    /// Reported by the worker and therefore not trusted on its own: the engine
    /// clamps it between the request's capture time and the moment the result
    /// actually arrived, so it can neither predate its own start nor postdate
    /// its own delivery.
    #[serde(default)]
    pub completed_mono_ms: u64,
}

/// In-process oracle output. Private fields prevent deserialized or modified
/// results from bypassing deterministic validation on the receive path.
#[derive(Debug, Clone)]
pub struct VerifiedSurvivalSimulation {
    request: SurvivalSimulationRequest,
    result: SurvivalSimulationResult,
}

impl VerifiedSurvivalSimulation {
    pub fn run(request: SurvivalSimulationRequest) -> Self {
        let result = simulate_request(&request);
        Self { request, result }
    }

    /// A short-lived optional permit can expire while the worker is queued or
    /// searching. No partial search result is an authenticated simulation.
    /// The daemon supplies a physical deadline and a revocable dispatch guard.
    pub fn run_guarded(
        request: SurvivalSimulationRequest,
        mut still_authorized: impl FnMut() -> bool,
    ) -> Option<Self> {
        let result = simulate_request_guarded(&request, &mut still_authorized)?;
        Some(Self { request, result })
    }

    pub fn result(&self) -> &SurvivalSimulationResult {
        &self.result
    }

    pub fn set_completion_time(&mut self, monotonic_ms: u64) {
        self.result.completed_mono_ms = monotonic_ms;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SimulationStatus {
    pub explored_candidates: usize,
    pub beam_width: usize,
    pub horizon: usize,
}

impl Default for SimulationStatus {
    fn default() -> Self {
        Self {
            explored_candidates: 0,
            beam_width: SIMULATION_BEAM_WIDTH,
            horizon: SIMULATION_HORIZON,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SurvivalEvolutionStatus {
    #[serde(default)]
    pub associative_shadow: super::associative_survival::AssociativeSurvivalStatus,
    pub lifecycle: SurvivalLifecycle,
    pub readiness: SurvivalReadiness,
    pub generation: u64,
    pub active_frames: usize,
    pub retained_episodes: usize,
    pub retained_strategies: usize,
    pub simulations_completed: u64,
    pub rejected_stale_results: u64,
    /// Times the scheduler asked for work carrying a world the engine has not
    /// observed yet. Nothing was computed, so this is not a stale result -
    /// counting the two together showed 1,136 "stale results" against a single
    /// completed simulation, which is not a diagnosis anyone can act on.
    pub work_requests_unobserved_world: u64,
    /// Times the scheduler asked and there was simply no closed scar waiting.
    ///
    /// The most likely reason for a quiet learner, and the one with no counter
    /// at all until now: "I asked a thousand times and there was never
    /// anything to do" and "I asked and was refused" lead to entirely
    /// different investigations.
    pub work_requests_no_pending: u64,
    pub dropped_optional_work: u64,
    pub dropped_signals: u64,
    pub last_closure: Option<EpisodeClosure>,
    pub blocker: SurvivalBlocker,
    pub last_observed_cycle: u64,
    pub source_availability: SurvivalSourceAvailability,
    pub prearm_intents_total: u64,
    #[serde(default)]
    pub prearm_would_apply_total: u64,
    #[serde(default)]
    pub prearm_applied_total: u64,
    #[serde(default)]
    pub prearm_rejected_total: u64,
    #[serde(default)]
    pub health_regressions_total: u64,
    #[serde(default)]
    pub recovery_summaries_total: u64,
    #[serde(default)]
    pub last_recovery_summary: Option<SurvivalRecoverySummary>,
    #[serde(default)]
    pub validated_components_total: u64,
    #[serde(default)]
    pub whole_strategy_gold_total: u64,
}

impl Default for SurvivalEvolutionStatus {
    fn default() -> Self {
        Self {
            associative_shadow: Default::default(),
            lifecycle: SurvivalLifecycle::Idle,
            readiness: SurvivalReadiness::Shadow,
            generation: 0,
            active_frames: 0,
            retained_episodes: 0,
            retained_strategies: 0,
            simulations_completed: 0,
            rejected_stale_results: 0,
            work_requests_unobserved_world: 0,
            work_requests_no_pending: 0,
            dropped_optional_work: 0,
            dropped_signals: 0,
            last_closure: None,
            blocker: SurvivalBlocker::ShadowWarmup,
            last_observed_cycle: 0,
            source_availability: SurvivalSourceAvailability::default(),
            prearm_intents_total: 0,
            prearm_would_apply_total: 0,
            prearm_applied_total: 0,
            prearm_rejected_total: 0,
            health_regressions_total: 0,
            recovery_summaries_total: 0,
            last_recovery_summary: None,
            validated_components_total: 0,
            whole_strategy_gold_total: 0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SurvivalObservation {
    pub status: SurvivalEvolutionStatus,
    pub prearm_intent: Option<SurvivalStrategyIntent>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SurvivalEvolutionPersisted {
    pub schema_version: u16,
    #[serde(default)]
    pub origin: InstallationId,
    #[serde(default)]
    pub capability_revision: u64,
    #[serde(default)]
    pub context_schema_version: u16,
    pub episodes: Vec<SurvivalEpisode>,
    pub strategies: Vec<SurvivalStrategy>,
    #[serde(default)]
    pub pending_evidence: Vec<PendingSurvivalEvidence>,
    /// PairGold joins that reached a terminal rejection. Candidates are queued
    /// separately from PairGold, so this durable handoff prevents a rejected
    /// pair from leaving its EvidenceCandidate in Hold forever across restart.
    #[serde(default)]
    pub rejected_pair_gold_ids: Vec<u128>,
    /// Capacity refuses new candidates rather than silently evicting an older
    /// durable claim. Keep the count and bounded identities for audit/restart.
    #[serde(default)]
    pub pending_evidence_capacity_rejected_total: u64,
    #[serde(default)]
    pub pending_evidence_capacity_rejected_ids: Vec<EvidenceId>,
}

impl Default for SurvivalEvolutionPersisted {
    fn default() -> Self {
        Self {
            schema_version: SURVIVAL_SCHEMA_VERSION,
            origin: InstallationId::UNKNOWN,
            capability_revision: 0,
            context_schema_version: 0,
            episodes: Vec::new(),
            strategies: Vec::new(),
            pending_evidence: Vec::new(),
            rejected_pair_gold_ids: Vec::new(),
            pending_evidence_capacity_rejected_total: 0,
            pending_evidence_capacity_rejected_ids: Vec::new(),
        }
    }
}

impl SurvivalEvolutionPersisted {
    pub fn retain_authority_for(
        &mut self,
        origin: InstallationId,
        capability_revision: u64,
        context_schema_version: u16,
    ) -> bool {
        let authoritative = self.origin.is_known()
            && origin.is_known()
            && self.origin == origin
            && self.capability_revision != 0
            && self.capability_revision == capability_revision
            && self.context_schema_version == SURVIVAL_CONTEXT_SCHEMA_VERSION
            && context_schema_version == SURVIVAL_CONTEXT_SCHEMA_VERSION;
        if !authoritative {
            self.strategies.clear();
            self.pending_evidence.clear();
        } else {
            retain_contextual_component_authority(self);
            self.pending_evidence.retain(|pending| {
                pending.identity.capability_revision == capability_revision
                    && !pending.identity.kill_switch
                    && !pending.identity.sleeping
                    && candidate_is_judgable(&pending.candidate)
            });
        }
        authoritative
    }

    fn clear_component_authority(&mut self) {
        for strategy in &mut self.strategies {
            strategy.component_evidence.clear();
            strategy.whole_strategy_gold = false;
        }
        self.pending_evidence.clear();
    }
}

fn candidate_is_judgable(candidate: &EvidenceCandidate) -> bool {
    candidate.evidence_id().0 != 0
        && candidate.experiment_id() != 0
        && candidate.intervention().context().provenance == EvidenceProvenance::ObservedLocal
        && matches!(
            candidate.intervention().attribution_confidence(),
            AttributionConfidence::Known(_)
        )
        && candidate.confidence().is_finite()
        && (0.0..=1.0).contains(&candidate.confidence())
        && candidate.repetitions() > 0
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PersistedStateError {
    UnsupportedSchema,
    TooLarge,
    InvalidJson,
}

impl std::fmt::Display for PersistedStateError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::UnsupportedSchema => "unsupported survival state schema",
            Self::TooLarge => "survival state exceeds serialized size limit",
            Self::InvalidJson => "invalid survival state",
        })
    }
}

impl std::error::Error for PersistedStateError {}

pub fn sanitize_persisted_json(
    bytes: &[u8],
) -> Result<SurvivalEvolutionPersisted, PersistedStateError> {
    if bytes.len() > MAX_PERSISTED_STATE_BYTES {
        return Err(PersistedStateError::TooLarge);
    }
    let state = serde_json::from_slice(bytes).map_err(|_| PersistedStateError::InvalidJson)?;
    sanitize_persisted_state(state)
}

pub fn sanitize_persisted_state(
    mut state: SurvivalEvolutionPersisted,
) -> Result<SurvivalEvolutionPersisted, PersistedStateError> {
    if state.schema_version > SURVIVAL_SCHEMA_VERSION {
        return Err(PersistedStateError::UnsupportedSchema);
    }
    let legacy_v1 = state.schema_version < SURVIVAL_SCHEMA_VERSION;
    state.schema_version = SURVIVAL_SCHEMA_VERSION;

    let mut episodes: VecDeque<_> = state
        .episodes
        .drain(..)
        .filter_map(sanitize_episode)
        .collect();
    let ambiguous_decision_ids = ambiguous_decision_ids(&episodes);
    discard_ambiguous_episode_ids(&mut episodes);
    invalidate_ambiguous_decision_ids(&mut episodes, &ambiguous_decision_ids);
    cap_episode_decisions(&mut episodes);
    if legacy_v1 {
        // Earlier schemas predate the current Survival provenance contract.
        // Preserve the descriptive
        // incident history, but never let an upgrade manufacture authority.
        for episode in &mut episodes {
            episode.authority_eligible = false;
            for decision in &mut episode.decisions {
                decision.authority_eligible = false;
                decision.survival_support = None;
            }
            if episode.recovery_summary.is_some() {
                episode.recovery_summary = SurvivalRecoverySummary::from_episode(episode);
            }
        }
        state.pending_evidence.clear();
    }
    while episodes.len() > MAX_EPISODES {
        episodes.pop_front();
    }

    let mut strategies: VecDeque<_> = state
        .strategies
        .drain(..)
        .filter_map(|strategy| sanitize_strategy(strategy, &episodes))
        .collect();
    discard_ambiguous_strategy_ids(&mut strategies);
    while strategies.len() > MAX_STRATEGIES {
        strategies.pop_front();
    }
    dedupe_persisted_component_evidence(&mut strategies, &episodes);

    let mut seen_evidence = std::collections::HashSet::new();
    state.pending_evidence.retain(|pending| {
        candidate_is_judgable(&pending.candidate)
            && pending.enqueued_cycle > 0
            && pending.identity.revision > 0
            && seen_evidence.insert(pending.candidate.evidence_id())
    });
    if state.pending_evidence.len() > MAX_PENDING_SURVIVAL_EVIDENCE {
        let keep_from = state
            .pending_evidence
            .len()
            .saturating_sub(MAX_PENDING_SURVIVAL_EVIDENCE);
        state.pending_evidence.drain(..keep_from);
    }
    state.rejected_pair_gold_ids.retain(|pair_id| *pair_id != 0);
    state.rejected_pair_gold_ids.sort_unstable();
    state.rejected_pair_gold_ids.dedup();
    if state.rejected_pair_gold_ids.len() > MAX_PAIR_GOLD_TERMINALS {
        let keep_from = state
            .rejected_pair_gold_ids
            .len()
            .saturating_sub(MAX_PAIR_GOLD_TERMINALS);
        state.rejected_pair_gold_ids.drain(..keep_from);
    }
    state
        .pending_evidence_capacity_rejected_ids
        .retain(|id| id.0 != 0);
    state.pending_evidence_capacity_rejected_ids.dedup();
    if state.pending_evidence_capacity_rejected_ids.len()
        > MAX_SURVIVAL_EVIDENCE_CAPACITY_REJECTIONS
    {
        let keep_from = state
            .pending_evidence_capacity_rejected_ids
            .len()
            .saturating_sub(MAX_SURVIVAL_EVIDENCE_CAPACITY_REJECTIONS);
        state
            .pending_evidence_capacity_rejected_ids
            .drain(..keep_from);
    }

    state.episodes = episodes.into_iter().collect();
    state.strategies = strategies.into_iter().collect();
    compact_persisted_state_to_limit(state, MAX_PERSISTED_STATE_BYTES)
}

/// Keeps the newest usable history when a bounded state still exceeds its
/// serialized budget. The order is stable: oldest decision/frame detail goes
/// first, then the oldest episode and any strategy that lost its provenance.
fn compact_persisted_state_to_limit(
    mut state: SurvivalEvolutionPersisted,
    maximum_bytes: usize,
) -> Result<SurvivalEvolutionPersisted, PersistedStateError> {
    loop {
        let encoded_len = persisted_state_encoded_len(&state)?;
        if encoded_len <= maximum_bytes {
            return Ok(state);
        }

        let excess = encoded_len.saturating_sub(maximum_bytes);
        if trim_oldest_detail(&mut state, excess.saturating_add(1_024)) {
            refresh_persisted_component_authority(&mut state);
            continue;
        }

        if !state.episodes.is_empty() {
            state.episodes.remove(0);
            remove_strategies_without_retained_sources(&mut state);
            continue;
        }

        if !state.pending_evidence.is_empty() {
            state.pending_evidence.remove(0);
            continue;
        }

        // Every compactable payload reaches the empty bounded state above.
        // Keep TooLarge for a future schema whose minimum representation alone
        // exceeds the supplied budget.
        return Err(PersistedStateError::TooLarge);
    }
}

fn persisted_state_encoded_len(
    state: &SurvivalEvolutionPersisted,
) -> Result<usize, PersistedStateError> {
    // Checkpoint writes use `write_json_transactional`, which serializes
    // pretty JSON. This must be the budget authority so a state accepted here
    // can also be loaded from its on-disk representation.
    serde_json::to_vec_pretty(state)
        .map(|encoded| encoded.len())
        .map_err(|_| PersistedStateError::InvalidJson)
}

/// Removes non-summary detail only. Each episode retains its first onset
/// frame and final recovery frame, while decisions retain their newest data.
fn trim_oldest_detail(state: &mut SurvivalEvolutionPersisted, target_bytes: usize) -> bool {
    let mut removed_bytes = 0_usize;
    for episode in &mut state.episodes {
        while removed_bytes < target_bytes {
            let oldest_decision = episode.decisions.first().map(|decision| {
                (
                    decision.observed_cycle,
                    decision.observed_mono_ms,
                    serialized_detail_len(decision),
                )
            });
            let oldest_interior_frame = (episode.frames.len() > 2).then(|| {
                let frame = &episode.frames[1];
                (
                    frame.capture_cycle,
                    frame.monotonic_ms,
                    serialized_detail_len(frame),
                )
            });
            match (oldest_decision, oldest_interior_frame) {
                (Some(decision), Some(frame)) if decision.0 <= frame.0 => {
                    episode.decisions.remove(0);
                    removed_bytes = removed_bytes.saturating_add(decision.2);
                }
                (Some(_), Some(frame)) => {
                    episode.frames.remove(1);
                    removed_bytes = removed_bytes.saturating_add(frame.2);
                }
                (Some(decision), None) => {
                    episode.decisions.remove(0);
                    removed_bytes = removed_bytes.saturating_add(decision.2);
                }
                (None, Some(frame)) => {
                    episode.frames.remove(1);
                    removed_bytes = removed_bytes.saturating_add(frame.2);
                }
                (None, None) => break,
            }
        }
        if removed_bytes >= target_bytes {
            break;
        }
    }
    removed_bytes != 0
}

fn serialized_detail_len<T: Serialize>(detail: &T) -> usize {
    serde_json::to_vec_pretty(detail)
        .map(|encoded| encoded.len().saturating_add(1))
        .unwrap_or(1)
}

fn remove_strategies_without_retained_sources(state: &mut SurvivalEvolutionPersisted) {
    let retained_episode_ids: Vec<_> = state.episodes.iter().map(|episode| episode.id).collect();
    for strategy in &mut state.strategies {
        strategy
            .source_episode_ids
            .retain(|source_id| retained_episode_ids.contains(source_id));
        strategy.source_episode_ids.sort_unstable();
        strategy.source_episode_ids.dedup();
    }
    state
        .strategies
        .retain(|strategy| !strategy.source_episode_ids.is_empty());
    refresh_persisted_component_authority(state);
}

fn sanitize_episode(mut episode: SurvivalEpisode) -> Option<SurvivalEpisode> {
    if episode.id == 0 || !fingerprint_valid(episode.fingerprint) {
        return None;
    }
    let closure = episode
        .closure
        .unwrap_or(EpisodeClosure::Censored(CensorReason::RestoredActive));
    episode.closure = Some(closure);
    episode.closed_mono_ms = Some(
        episode
            .closed_mono_ms
            .unwrap_or(episode.started_mono_ms)
            .max(episode.started_mono_ms),
    );
    episode.peak_severity_q = episode.peak_severity_q.min(10_000);
    episode.relapse_count = episode.relapse_count.min(MAX_FRAMES as u16);
    episode.model_advice = episode.model_advice.and_then(|advice| {
        let advice = advice.sanitize()?;
        let cycle_valid = advice.captured_cycle >= episode.incident_started_cycle
            && advice.captured_cycle <= episode.last_observed_cycle;
        (advice.episode_id == episode.id
            && advice.peak_severity_q <= episode.peak_severity_q
            && cycle_valid)
            .then_some(advice)
    });
    episode.frames.retain(frame_valid);
    episode
        .frames
        .sort_by_key(|frame| (frame.capture_cycle, frame.monotonic_ms));
    if episode.frames.len() > MAX_FRAMES {
        // Preserve the onset summary plus the newest observations, which
        // include recovery. Interior frames are compactable detail.
        let onset = episode.frames.remove(0);
        let retained_start = episode.frames.len() - (MAX_FRAMES - 1);
        episode.frames.drain(..retained_start);
        episode.frames.insert(0, onset);
    }
    let episode_authority_eligible = episode.authority_eligible;
    for decision in &mut episode.decisions {
        // Older checkpoints may have treated a local `Reverted` label as
        // proof of complete recovery. This persisted record has no exact
        // Applied parent or per-effect ACK, so it must not be resurrected
        // into Survival component credit by a matching origin/schema.
        decision.authority_eligible &= episode_authority_eligible
            && decision.disposition == DecisionDisposition::Applied
            && decision_cycles_valid(decision.proposed_cycle, decision.observed_cycle, u64::MAX);
        decision.survival_support = decision
            .survival_support
            .take()
            .filter(survival_support_structurally_valid);
    }
    episode
        .decisions
        .sort_by_key(|decision| (decision.observed_cycle, decision.decision_id));
    if episode.recovery_summary.is_some() {
        episode.recovery_summary = SurvivalRecoverySummary::from_episode(&episode);
    }
    Some(episode)
}

fn discard_ambiguous_episode_ids(episodes: &mut VecDeque<SurvivalEpisode>) {
    let mut seen = Vec::with_capacity(episodes.len());
    let mut ambiguous = Vec::new();
    for episode in episodes.iter() {
        if seen.contains(&episode.id) {
            if !ambiguous.contains(&episode.id) {
                ambiguous.push(episode.id);
            }
        } else {
            seen.push(episode.id);
        }
    }
    episodes.retain(|episode| !ambiguous.contains(&episode.id));
}

fn ambiguous_decision_ids(episodes: &VecDeque<SurvivalEpisode>) -> Vec<DecisionId> {
    let mut seen = Vec::new();
    let mut ambiguous = Vec::new();
    for decision in episodes.iter().flat_map(|episode| &episode.decisions) {
        if seen.contains(&decision.decision_id) {
            if !ambiguous.contains(&decision.decision_id) {
                ambiguous.push(decision.decision_id);
            }
        } else {
            seen.push(decision.decision_id);
        }
    }
    ambiguous
}

fn invalidate_ambiguous_decision_ids(
    episodes: &mut VecDeque<SurvivalEpisode>,
    ambiguous: &[DecisionId],
) {
    for decision in episodes
        .iter_mut()
        .flat_map(|episode| &mut episode.decisions)
    {
        if ambiguous.contains(&decision.decision_id) {
            decision.authority_eligible = false;
            decision.survival_support = None;
        }
    }
}

fn cap_episode_decisions(episodes: &mut VecDeque<SurvivalEpisode>) {
    for episode in episodes {
        if episode.decisions.len() > MAX_DECISIONS_PER_EPISODE {
            let start = episode.decisions.len() - MAX_DECISIONS_PER_EPISODE;
            episode.decisions.drain(..start);
        }
    }
}

fn discard_ambiguous_strategy_ids(strategies: &mut VecDeque<SurvivalStrategy>) {
    let mut seen = Vec::with_capacity(strategies.len());
    let mut ambiguous = Vec::new();
    for strategy in strategies.iter() {
        if seen.contains(&strategy.id) {
            if !ambiguous.contains(&strategy.id) {
                ambiguous.push(strategy.id);
            }
        } else {
            seen.push(strategy.id);
        }
    }
    strategies.retain(|strategy| !ambiguous.contains(&strategy.id));
}

fn refresh_persisted_component_authority(state: &mut SurvivalEvolutionPersisted) {
    let episodes: VecDeque<_> = state.episodes.iter().cloned().collect();
    let mut strategies: VecDeque<_> = std::mem::take(&mut state.strategies).into();
    for strategy in &mut strategies {
        refresh_strategy_component_authority(strategy, &episodes);
    }
    dedupe_persisted_component_evidence(&mut strategies, &episodes);
    state.strategies = strategies.into_iter().collect();
}

fn retain_contextual_component_authority(state: &mut SurvivalEvolutionPersisted) {
    let episodes: VecDeque<_> = state.episodes.iter().cloned().collect();
    let origin = state.origin;
    let capability_revision = state.capability_revision;
    let mut strategies: VecDeque<_> = std::mem::take(&mut state.strategies).into();
    for strategy in &mut strategies {
        refresh_strategy_component_authority(strategy, &episodes);
        let evidence = std::mem::take(&mut strategy.component_evidence);
        let retained: Vec<_> = evidence
            .into_iter()
            .filter(|evidence| {
                component_evidence_matches_persisted_context(
                    evidence,
                    strategy,
                    &episodes,
                    origin,
                    capability_revision,
                )
            })
            .collect();
        strategy.component_evidence = retained;
        recompute_whole_strategy_gold(strategy, &episodes);
    }
    dedupe_persisted_component_evidence(&mut strategies, &episodes);
    state.strategies = strategies.into_iter().collect();
}

fn sanitize_strategy(
    mut strategy: SurvivalStrategy,
    episodes: &VecDeque<SurvivalEpisode>,
) -> Option<SurvivalStrategy> {
    if strategy.id == 0 || !fingerprint_valid(strategy.fingerprint) {
        return None;
    }
    strategy
        .source_episode_ids
        .retain(|id| episodes.iter().any(|episode| episode.id == *id));
    strategy.source_episode_ids.sort_unstable();
    strategy.source_episode_ids.dedup();
    if strategy.source_episode_ids.is_empty() {
        return None;
    }
    strategy.steps.retain(step_valid);
    if strategy.steps.is_empty() {
        return None;
    }
    strategy.steps.truncate(SIMULATION_HORIZON);
    strategy.uncertainty_q = strategy.uncertainty_q.min(10_000);
    strategy.family = ActuatorFamily::Coordinated;
    strategy.readiness = SurvivalReadiness::Shadow;
    strategy.bronze_advisory = true;
    refresh_strategy_component_authority(&mut strategy, episodes);
    Some(strategy)
}

fn retained_component_evidence(
    persisted_evidence: Vec<SurvivalComponentEvidence>,
    strategy: &SurvivalStrategy,
    episodes: &VecDeque<SurvivalEpisode>,
) -> Vec<SurvivalComponentEvidence> {
    let mut retained = Vec::with_capacity(persisted_evidence.len());
    for evidence in persisted_evidence.into_iter().rev() {
        if component_evidence_valid(&evidence, strategy, episodes)
            && retained.iter().all(|existing: &SurvivalComponentEvidence| {
                existing.pair_id != evidence.pair_id
                    && existing.treatment_decision_id != evidence.treatment_decision_id
            })
        {
            retained.push(evidence);
        }
    }
    retained.reverse();
    if retained.len() > MAX_SURVIVAL_COMPONENT_EVIDENCE {
        let start = retained.len() - MAX_SURVIVAL_COMPONENT_EVIDENCE;
        retained.drain(..start);
    }
    retained
}

fn refresh_strategy_component_authority(
    strategy: &mut SurvivalStrategy,
    episodes: &VecDeque<SurvivalEpisode>,
) {
    let persisted_evidence = std::mem::take(&mut strategy.component_evidence);
    let retained = retained_component_evidence(persisted_evidence, strategy, episodes);
    strategy.component_evidence = retained;
    recompute_whole_strategy_gold(strategy, episodes);
}

fn component_evidence_valid(
    evidence: &SurvivalComponentEvidence,
    strategy: &SurvivalStrategy,
    episodes: &VecDeque<SurvivalEpisode>,
) -> bool {
    if evidence.strategy_id != strategy.id
        || evidence.action_class != SafeActionClass::InteractionQos
    {
        return false;
    }
    if evidence.pair_id == 0
        || evidence.treatment_decision_id == DecisionId(0)
        || evidence.source_episode_id == 0
        || evidence.recurrence_episode_id == 0
        || evidence.source_episode_id == evidence.recurrence_episode_id
        || strategy.source_episode_ids.len() != 1
        || strategy.source_episode_ids[0] != evidence.source_episode_id
        || evidence.effect_micros <= 0
        || evidence.validated_cycle == 0
        || !strategy
            .steps
            .iter()
            .any(|step| step.action_class == evidence.action_class)
    {
        return false;
    }
    let (Some(source), Some(recurrence)) = (
        retained_episode(episodes, evidence.source_episode_id),
        retained_episode(episodes, evidence.recurrence_episode_id),
    ) else {
        return false;
    };
    if source.closure != Some(EpisodeClosure::Closed)
        || recurrence.closure != Some(EpisodeClosure::Closed)
        || !source.authority_eligible
        || !recurrence.authority_eligible
        || strategy.fingerprint != source.fingerprint
        || fingerprint_match_q(recurrence.fingerprint, strategy.fingerprint) < 7_500
    {
        return false;
    }
    let (Some(source_summary), Some(recurrence_summary)) =
        (source.recovery_summary, recurrence.recovery_summary)
    else {
        return false;
    };
    let (Some(time_gain), Some(auc_gain), Some(peak_gain)) = (
        positive_gain_bps(
            source_summary.time_to_stable_ms,
            recurrence_summary.time_to_stable_ms,
        ),
        positive_gain_bps(
            source_summary.severity_auc_q_ms,
            recurrence_summary.severity_auc_q_ms,
        ),
        signed_gain_bps(
            u64::from(source_summary.peak_severity_q),
            u64::from(recurrence_summary.peak_severity_q),
        ),
    ) else {
        return false;
    };
    let Some((treatment, support)) = matching_support_for_evidence(recurrence, evidence) else {
        return false;
    };
    clean_authoritative_summary(source_summary)
        && clean_authoritative_summary(recurrence_summary)
        && recurrence.relapse_count <= source.relapse_count
        && time_gain >= SURVIVAL_MIN_RECOVERY_GAIN_BPS
        && auc_gain >= SURVIVAL_MIN_RECOVERY_GAIN_BPS
        && peak_gain >= -SURVIVAL_MAX_PEAK_REGRESSION_BPS
        && evidence.recovery_time_gain_bps == time_gain
        && evidence.severity_auc_gain_bps == auc_gain
        && evidence.peak_gain_bps == peak_gain
        && evidence.validated_cycle >= recurrence.incident_started_cycle
        && evidence.validated_cycle >= source.incident_started_cycle
        && evidence.validated_cycle >= treatment.observed_cycle
        && support.context_match_q >= 7_500
}

fn retained_episode(
    episodes: &VecDeque<SurvivalEpisode>,
    episode_id: u64,
) -> Option<&SurvivalEpisode> {
    episodes.iter().find(|episode| episode.id == episode_id)
}

fn matching_support_for_evidence<'a>(
    recurrence: &'a SurvivalEpisode,
    evidence: &SurvivalComponentEvidence,
) -> Option<(&'a ProjectedDecision, &'a SurvivalSupportTag)> {
    recurrence
        .decisions
        .iter()
        .find(|decision| {
            decision.decision_id == evidence.treatment_decision_id
                && matches!(
                    decision.disposition,
                    DecisionDisposition::Applied | DecisionDisposition::Reverted
                )
                && decision.authority_eligible
                && decision_belongs_to_closed_episode(recurrence, decision)
                && decision.survival_support.as_ref().is_some_and(|support| {
                    survival_support_structurally_valid(support)
                        && support.strategy_id == evidence.strategy_id
                        && support.source_episode_id == evidence.source_episode_id
                        && support.recurrence_episode_id == evidence.recurrence_episode_id
                        && support.action_class == evidence.action_class
                        && support.advised_cycle <= decision.proposed_cycle
                        && decision.proposed_cycle <= support.valid_through_cycle
                        && support.context_match_q >= 7_500
                })
        })
        .and_then(|decision| {
            decision
                .survival_support
                .as_ref()
                .map(|support| (decision, support))
        })
}

fn component_evidence_is_whole_strategy_gold(
    evidence: &SurvivalComponentEvidence,
    strategy: &SurvivalStrategy,
    episodes: &VecDeque<SurvivalEpisode>,
) -> bool {
    if !component_evidence_valid(evidence, strategy, episodes)
        || !strategy_is_single_component(strategy, evidence.action_class)
    {
        return false;
    }
    let Some(recurrence) = retained_episode(episodes, evidence.recurrence_episode_id) else {
        return false;
    };
    let Some((_, tag)) = matching_support_for_evidence(recurrence, evidence) else {
        return false;
    };
    survival_supported_action_classes(recurrence, tag).len() == 1
}

fn recompute_whole_strategy_gold(
    strategy: &mut SurvivalStrategy,
    episodes: &VecDeque<SurvivalEpisode>,
) {
    let whole_strategy_gold = strategy
        .component_evidence
        .iter()
        .any(|evidence| component_evidence_is_whole_strategy_gold(evidence, strategy, episodes));
    strategy.whole_strategy_gold = whole_strategy_gold;
}

fn strategy_is_single_component(
    strategy: &SurvivalStrategy,
    action_class: SafeActionClass,
) -> bool {
    let mut classes = Vec::with_capacity(strategy.steps.len());
    for step in &strategy.steps {
        if !classes.contains(&step.action_class) {
            classes.push(step.action_class);
        }
    }
    classes.len() == 1 && classes[0] == action_class
}

fn component_evidence_matches_persisted_context(
    evidence: &SurvivalComponentEvidence,
    strategy: &SurvivalStrategy,
    episodes: &VecDeque<SurvivalEpisode>,
    origin: InstallationId,
    capability_revision: u64,
) -> bool {
    let Some(recurrence) = retained_episode(episodes, evidence.recurrence_episode_id) else {
        return false;
    };
    component_evidence_valid(evidence, strategy, episodes)
        && matching_support_for_evidence(recurrence, evidence).is_some_and(|(_, support)| {
            support.installation_id == origin.0
                && support.capability_revision == capability_revision
        })
}

fn decision_belongs_to_closed_episode(
    episode: &SurvivalEpisode,
    decision: &ProjectedDecision,
) -> bool {
    decision.proposed_cycle >= episode.incident_started_cycle
        && decision.observed_cycle >= decision.proposed_cycle
        && episode
            .closed_cycle
            .is_none_or(|closed_cycle| decision.observed_cycle <= closed_cycle)
}

fn dedupe_persisted_component_evidence(
    strategies: &mut VecDeque<SurvivalStrategy>,
    episodes: &VecDeque<SurvivalEpisode>,
) {
    let mut retained_pair_ids = Vec::new();
    let mut retained_treatment_ids = Vec::new();
    for strategy in strategies.iter_mut().rev() {
        let persisted_evidence = std::mem::take(&mut strategy.component_evidence);
        let mut retained = Vec::with_capacity(persisted_evidence.len());
        for evidence in persisted_evidence.into_iter().rev() {
            if !retained_pair_ids.contains(&evidence.pair_id)
                && !retained_treatment_ids.contains(&evidence.treatment_decision_id)
            {
                retained_pair_ids.push(evidence.pair_id);
                retained_treatment_ids.push(evidence.treatment_decision_id);
                retained.push(evidence);
            }
        }
        retained.reverse();
        strategy.component_evidence = retained;
        recompute_whole_strategy_gold(strategy, episodes);
    }
}

fn fingerprint_valid(fingerprint: IncidentFingerprint) -> bool {
    fingerprint.feature_digest_q <= 10_000
}

fn health_counter_increased(
    current: SurvivalHealthSnapshot,
    previous: SurvivalHealthSnapshot,
) -> bool {
    current.failures_total > previous.failures_total
        || current.rollback_failures_total > previous.rollback_failures_total
        || current.decision_event_drops_total > previous.decision_event_drops_total
        || current.protected_admissions_total > previous.protected_admissions_total
}

fn health_counter_decreased(
    current: SurvivalHealthSnapshot,
    previous: SurvivalHealthSnapshot,
) -> bool {
    current.failures_total < previous.failures_total
        || current.rollback_failures_total < previous.rollback_failures_total
        || current.decision_event_drops_total < previous.decision_event_drops_total
        || current.protected_admissions_total < previous.protected_admissions_total
}

fn frame_valid(frame: &SurvivalFrame) -> bool {
    frame.peak_severity_q <= 10_000 && frame.feature_digest_q <= 10_000
}

fn step_valid(step: &StrategyStep) -> bool {
    (100..=60_000).contains(&step.ttl_ms) && step.intensity_q <= 10_000
}

fn original_family_for(action_class: SafeActionClass) -> Option<ActuatorFamily> {
    match action_class {
        SafeActionClass::InteractionQos => Some(ActuatorFamily::InteractionQos),
        SafeActionClass::InteractiveIoRelease => Some(ActuatorFamily::IoShaping),
        SafeActionClass::TemporalBoost => Some(ActuatorFamily::Boost),
        SafeActionClass::CancelOptionalCompute
        | SafeActionClass::ReduceSpeculation
        | SafeActionClass::TuneBudget => None,
    }
}

fn default_coordinated_family() -> ActuatorFamily {
    ActuatorFamily::Coordinated
}

#[derive(Debug, Clone)]
struct ActiveEpisode {
    episode: SurvivalEpisode,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EpisodeLocation {
    Active,
    Closed(usize),
}

#[derive(Debug, Clone)]
struct PendingSimulation {
    identity: WorldIdentity,
    episode: SurvivalEpisode,
}

#[derive(Debug, Clone)]
pub struct SurvivalEvolutionEngine {
    associative_shadow: super::associative_survival::AssociativeSurvival,
    lifecycle: SurvivalLifecycle,
    readiness: SurvivalReadiness,
    generation: u64,
    current_identity: Option<WorldIdentity>,
    active: Option<ActiveEpisode>,
    active_prearm_intent: Option<SurvivalStrategyIntent>,
    pending_simulation: Option<PendingSimulation>,
    // Only a contextual restore can prove archived scars belong to this host.
    restored_local_episodes: Vec<(u64, u64)>,
    in_flight_simulation: Option<SurvivalSimulationRequest>,
    prehistory: VecDeque<SurvivalFrame>,
    episodes: VecDeque<SurvivalEpisode>,
    strategies: VecDeque<SurvivalStrategy>,
    pending_evidence: VecDeque<PendingSurvivalEvidence>,
    rejected_pair_gold_ids: VecDeque<u128>,
    pending_evidence_capacity_rejected_total: u64,
    pending_evidence_capacity_rejected_ids: VecDeque<EvidenceId>,
    next_episode_id: u64,
    next_strategy_id: u64,
    consecutive_healthy_cycles: u64,
    healthy_started_mono_ms: Option<u64>,
    healthy_baseline_p95_ms: Option<f32>,
    last_health: Option<SurvivalHealthSnapshot>,
    health_regression_this_cycle: bool,
    health_regressions_total: u64,
    recovery_summaries_total: u64,
    last_recovery_summary: Option<SurvivalRecoverySummary>,
    simulations_completed: u64,
    rejected_stale_results: u64,
    work_requests_unobserved_world: u64,
    work_requests_no_pending: u64,
    dropped_optional_work: u64,
    dropped_signals: u64,
    last_closure: Option<EpisodeClosure>,
    simulation_status: SimulationStatus,
    persistence_revision: u64,
    blocker: SurvivalBlocker,
    last_observed_cycle: u64,
    source_availability: SurvivalSourceAvailability,
    prearm_intents_total: u64,
    prearm_would_apply_total: u64,
    prearm_applied_total: u64,
    prearm_rejected_total: u64,
}

impl Default for SurvivalEvolutionEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl SurvivalEvolutionEngine {
    pub fn new() -> Self {
        Self {
            associative_shadow: Default::default(),
            lifecycle: SurvivalLifecycle::Idle,
            readiness: SurvivalReadiness::Shadow,
            generation: 1,
            current_identity: None,
            active: None,
            active_prearm_intent: None,
            pending_simulation: None,
            restored_local_episodes: Vec::new(),
            in_flight_simulation: None,
            prehistory: VecDeque::with_capacity(MAX_FRAMES),
            episodes: VecDeque::with_capacity(MAX_EPISODES),
            strategies: VecDeque::with_capacity(MAX_STRATEGIES),
            pending_evidence: VecDeque::with_capacity(MAX_PENDING_SURVIVAL_EVIDENCE),
            rejected_pair_gold_ids: VecDeque::with_capacity(MAX_PAIR_GOLD_TERMINALS),
            pending_evidence_capacity_rejected_total: 0,
            pending_evidence_capacity_rejected_ids: VecDeque::with_capacity(
                MAX_SURVIVAL_EVIDENCE_CAPACITY_REJECTIONS,
            ),
            next_episode_id: 1,
            next_strategy_id: 1,
            consecutive_healthy_cycles: 0,
            healthy_started_mono_ms: None,
            healthy_baseline_p95_ms: None,
            last_health: None,
            health_regression_this_cycle: false,
            health_regressions_total: 0,
            recovery_summaries_total: 0,
            last_recovery_summary: None,
            simulations_completed: 0,
            rejected_stale_results: 0,
            work_requests_unobserved_world: 0,
            work_requests_no_pending: 0,
            dropped_optional_work: 0,
            dropped_signals: 0,
            last_closure: None,
            simulation_status: SimulationStatus::default(),
            persistence_revision: 0,
            blocker: SurvivalBlocker::ShadowWarmup,
            last_observed_cycle: 0,
            source_availability: SurvivalSourceAvailability::default(),
            prearm_intents_total: 0,
            prearm_would_apply_total: 0,
            prearm_applied_total: 0,
            prearm_rejected_total: 0,
        }
    }

    pub fn from_persisted(state: SurvivalEvolutionPersisted) -> Result<Self, PersistedStateError> {
        let mut state = sanitize_persisted_state(state)?;
        // A context-free restore can recover descriptive history and Bronze
        // strategies, never local Gold authority from a checkpoint alone.
        state.clear_component_authority();
        Ok(Self::from_sanitized_persisted(state))
    }

    pub fn from_persisted_for_context(
        state: SurvivalEvolutionPersisted,
        origin: InstallationId,
        capability_revision: u64,
        context_schema_version: u16,
    ) -> Result<Self, PersistedStateError> {
        let schema_is_current = state.schema_version == SURVIVAL_SCHEMA_VERSION;
        let mut state = sanitize_persisted_state(state)?;
        let compatible = if schema_is_current {
            state.retain_authority_for(origin, capability_revision, context_schema_version)
        } else {
            // A schema migration does not carry component-level authority.
            // Preserve the incident history, but do not retain a strategy
            // whose provenance format predates the current contract.
            state.strategies.clear();
            state.pending_evidence.clear();
            false
        };
        let mut engine = Self::from_sanitized_persisted(state);
        engine.restored_local_episodes = engine
            .episodes
            .iter()
            .map(|episode| {
                let capability = if compatible
                    && episode
                        .closed_identity
                        .is_some_and(|identity| identity.capability_revision == capability_revision)
                {
                    capability_revision
                } else {
                    0
                };
                (episode.id, capability)
            })
            .collect();
        Ok(engine)
    }

    fn from_sanitized_persisted(state: SurvivalEvolutionPersisted) -> Self {
        let next_episode_id = state
            .episodes
            .iter()
            .map(|episode| episode.id)
            .max()
            .unwrap_or(0)
            .saturating_add(1)
            .max(1);
        let next_strategy_id = state
            .strategies
            .iter()
            .map(|strategy| strategy.id)
            .max()
            .unwrap_or(0)
            .saturating_add(1)
            .max(1);
        let mut pending_evidence: VecDeque<_> = state.pending_evidence.into();
        for pending in &mut pending_evidence {
            pending.restored = true;
        }
        Self {
            episodes: state.episodes.into(),
            strategies: state.strategies.into(),
            pending_evidence,
            rejected_pair_gold_ids: state.rejected_pair_gold_ids.into(),
            pending_evidence_capacity_rejected_total: state
                .pending_evidence_capacity_rejected_total,
            pending_evidence_capacity_rejected_ids: state
                .pending_evidence_capacity_rejected_ids
                .into(),
            next_episode_id,
            next_strategy_id,
            ..Self::new()
        }
    }

    pub fn observe(
        &mut self,
        world: &WorldStateSnapshot,
        monotonic_ms: u64,
        signals: &[IncidentSignal],
        p95_ms: f32,
    ) -> SurvivalObservation {
        self.observe_at_cycle_with_health(world, monotonic_ms, monotonic_ms, signals, p95_ms, None)
    }

    /// Observes one daemon cycle. The compatibility `observe` API uses
    /// monotonic time as its cycle coordinate for existing pure callers.
    pub fn observe_at_cycle(
        &mut self,
        world: &WorldStateSnapshot,
        cycle: u64,
        monotonic_ms: u64,
        signals: &[IncidentSignal],
        p95_ms: f32,
    ) -> SurvivalObservation {
        self.observe_at_cycle_with_health(world, cycle, monotonic_ms, signals, p95_ms, None)
    }

    /// Observes one cycle with daemon-provided cumulative health counters.
    /// Missing health is descriptive-only for compatibility callers.
    pub fn observe_at_cycle_with_health(
        &mut self,
        world: &WorldStateSnapshot,
        cycle: u64,
        monotonic_ms: u64,
        signals: &[IncidentSignal],
        p95_ms: f32,
        health: Option<SurvivalHealthSnapshot>,
    ) -> SurvivalObservation {
        self.observe_health(health);
        self.last_observed_cycle = cycle;
        if let Some(active) = self.active.as_mut() {
            active.episode.last_observed_cycle = cycle;
        }
        if world.identity.kill_switch {
            self.invalidate(CensorReason::KillSwitch);
            return self.observation(None);
        }
        if world.identity.sleeping {
            self.invalidate(CensorReason::Sleep);
            return self.observation(None);
        }
        if let Some(reason) = self
            .current_identity
            .and_then(|previous| authoritative_context_boundary(previous, world.identity))
        {
            // A daemon, capability, or session boundary makes the in-progress
            // episode incomparable. Censor it before adopting the new world so
            // all optional work from the old generation is cancelled together.
            self.invalidate(reason);
            self.current_identity = Some(world.identity);
            return self.observation(None);
        }

        self.current_identity = Some(world.identity);
        if self.active_prearm_intent.as_ref().is_some_and(|intent| {
            !intent
                .identity
                .accepts_recent_result_for(world.identity, u64::MAX)
        }) {
            self.active_prearm_intent = None;
        }

        let valid_signals = self.valid_signals(monotonic_ms, signals);
        let frame = frame_for(world, cycle, monotonic_ms, &valid_signals);
        self.push_prehistory(frame.clone());

        if self.active_timeout_elapsed(monotonic_ms) {
            self.close_active(
                monotonic_ms,
                cycle,
                EpisodeClosure::Censored(CensorReason::Timeout),
            );
        }

        let prearm_ready_at_onset = self.readiness == SurvivalReadiness::Prearm;
        if valid_signals.is_empty() {
            self.observe_stable(cycle, monotonic_ms, p95_ms);
        } else {
            self.reset_healthy_window();
            self.observe_incident(world, cycle, monotonic_ms, frame, &valid_signals);
            if self.active_prearm_intent.is_none() {
                // The recurrence id is only trustworthy after `observe_incident`
                // has created or updated the active episode.
                self.active_prearm_intent = self.advisory_prearm_intent_when_ready(
                    world,
                    &valid_signals,
                    prearm_ready_at_onset,
                );
            }
        }

        // Make the backlog visible every cycle, not only when a permit is
        // being taken.
        //
        // `reselect_pending_simulation` used to be reachable from exactly one
        // place: inside `take_simulation_request`. So after a restart a
        // restored scar existed in `episodes` and nowhere else - the scheduler
        // could not see there was work until it had already decided to ask for
        // a permit, and the daemon only asks when it believes something is
        // waiting. The same blind spot closed the gap after an episode was
        // closed or a simulation resolved: the next scar stayed invisible
        // until something else happened to request work.
        self.reselect_pending_simulation(world.identity);

        let prearm_intent = self.active_prearm_intent.clone();
        if prearm_intent.is_some() {
            self.prearm_intents_total = self.prearm_intents_total.saturating_add(1);
        }
        self.observation(prearm_intent)
    }

    pub fn invalidate(&mut self, reason: CensorReason) {
        self.generation = self.generation.saturating_add(1).max(1);
        self.close_active(
            self.active
                .as_ref()
                .map(|active| active.episode.started_mono_ms)
                .unwrap_or(0),
            self.active
                .as_ref()
                .map(|active| active.episode.last_observed_cycle)
                .unwrap_or(self.last_observed_cycle),
            EpisodeClosure::Censored(reason),
        );
        self.lifecycle = SurvivalLifecycle::Idle;
        self.pending_simulation = None;
        self.in_flight_simulation = None;
        self.active_prearm_intent = None;
        self.current_identity = None;
        self.last_health = None;
        self.health_regression_this_cycle = false;
        self.reset_healthy_window();
        self.readiness = SurvivalReadiness::Shadow;
        self.blocker = match reason {
            CensorReason::KillSwitch => SurvivalBlocker::KillSwitch,
            CensorReason::Sleep => SurvivalBlocker::Sleeping,
            _ => SurvivalBlocker::StaleResult,
        };
    }

    pub fn attach_decisions<I>(
        &mut self,
        identity: WorldIdentity,
        generation: u64,
        current_cycle: u64,
        decisions: I,
    ) -> bool
    where
        I: IntoIterator<Item = (DecisionId, DecisionDisposition, bool, u64, u64)>,
    {
        self.attach_projected_decisions(
            identity,
            generation,
            current_cycle,
            decisions.into_iter().map(
                |(decision_id, disposition, authority_eligible, proposed_cycle, observed_cycle)| {
                    ProjectedDecision {
                        decision_id,
                        disposition,
                        authority_eligible,
                        proposed_cycle,
                        observed_cycle,
                        observed_mono_ms: 0,
                        survival_support: None,
                    }
                },
            ),
        )
    }

    /// Support-aware attribution path for ledger projections. The tag is
    /// provenance only: an invalid tag is discarded while the terminal
    /// decision remains available as descriptive evidence.
    pub fn attach_projected_decisions<I>(
        &mut self,
        identity: WorldIdentity,
        generation: u64,
        current_cycle: u64,
        decisions: I,
    ) -> bool
    where
        I: IntoIterator<Item = ProjectedDecision>,
    {
        if !self.accepts_result(identity, generation) {
            self.rejected_stale_results = self.rejected_stale_results.saturating_add(1);
            return false;
        }
        let mut attached = false;
        for mut projected in decisions {
            if projected.disposition == DecisionDisposition::Settled
                || !decision_cycles_valid(
                    projected.proposed_cycle,
                    projected.observed_cycle,
                    current_cycle,
                )
                || self.has_projected_decision(projected.decision_id)
            {
                continue;
            }
            let locations = self.episode_locations_for_cycle(projected.observed_cycle);
            if locations.len() != 1 {
                continue;
            }
            let recurrence_episode_id = match locations[0] {
                EpisodeLocation::Active => self
                    .active
                    .as_ref()
                    .map(|active| active.episode.id)
                    .unwrap_or(0),
                EpisodeLocation::Closed(index) => self
                    .episodes
                    .get(index)
                    .map(|episode| episode.id)
                    .unwrap_or(0),
            };
            let support = projected.survival_support.take();
            projected.survival_support = support.and_then(|support| {
                support_matches_projection(
                    &support,
                    identity,
                    generation,
                    recurrence_episode_id,
                    projected.proposed_cycle,
                )
                .then_some(support)
            });
            // This bit is a projection of already-proven local attribution
            // and a clean treatment. Applied and cleanly reverted treatments
            // may carry it; every other terminal disposition is descriptive.
            // A recovered effect's own local `Reverted` receipt can be
            // retained descriptively. Survival has not joined that receipt
            // to ALL EffectLedger members and the original Applied parent;
            // do not let an in-memory caller bypass the daemon's same rule.
            projected.authority_eligible &= projected.disposition == DecisionDisposition::Applied;
            let changed = match locations[0] {
                EpisodeLocation::Active => {
                    let active = self.active.as_mut().expect("active attribution location");
                    projected.authority_eligible &= active.episode.authority_eligible;
                    append_decisions(&mut active.episode.decisions, vec![projected])
                }
                EpisodeLocation::Closed(index) => {
                    let episode = self
                        .episodes
                        .get_mut(index)
                        .expect("closed attribution location");
                    projected.authority_eligible &= episode.authority_eligible;
                    append_decisions(&mut episode.decisions, vec![projected])
                }
            };
            attached |= changed;
        }
        if attached {
            self.refresh_component_authority();
            self.persistence_revision = self.persistence_revision.saturating_add(1);
        }
        true
    }

    fn refresh_component_authority(&mut self) {
        let mut episodes = self.episodes.clone();
        if let Some(active) = self.active.as_ref() {
            episodes.push_back(active.episode.clone());
        }
        for strategy in &mut self.strategies {
            refresh_strategy_component_authority(strategy, &episodes);
        }
        dedupe_persisted_component_evidence(&mut self.strategies, &episodes);
    }

    /// Validates one already-measured PairGold outcome against the exact
    /// Survival provenance that supported its treatment decision. This is a
    /// pure, conservative join: it records only local component evidence and
    /// never changes generic PairGold, AIS, readiness, or action authority.
    pub fn join_pair_gold(
        &mut self,
        installation_id: InstallationId,
        current_cycle: u64,
        observation: SurvivalPairGoldObservation,
    ) -> SurvivalGoldJoinOutcome {
        let pair_id = observation.pair_id;
        let outcome = self.join_pair_gold_inner(installation_id, current_cycle, observation);
        if outcome == SurvivalGoldJoinOutcome::Rejected
            && pair_id != 0
            && !self.rejected_pair_gold_ids.contains(&pair_id)
        {
            if self.rejected_pair_gold_ids.len() >= MAX_PAIR_GOLD_TERMINALS {
                self.rejected_pair_gold_ids.pop_front();
            }
            self.rejected_pair_gold_ids.push_back(pair_id);
            self.persistence_revision = self.persistence_revision.saturating_add(1);
        }
        outcome
    }

    fn join_pair_gold_inner(
        &mut self,
        installation_id: InstallationId,
        current_cycle: u64,
        observation: SurvivalPairGoldObservation,
    ) -> SurvivalGoldJoinOutcome {
        if !pair_observation_is_eligible(observation, installation_id, current_cycle) {
            return SurvivalGoldJoinOutcome::Rejected;
        }
        let Some(identity) = self.current_identity else {
            return SurvivalGoldJoinOutcome::Rejected;
        };
        let Some((recurrence, treatment)) =
            self.projected_decision_with_episode(observation.treatment_decision_id)
        else {
            // The Ledger can deliver a PairGold observation before it has
            // projected the exact terminal receipt into this pure core. Keep
            // it retryable only while the current recurrence is still open;
            // once closed, an unknown DecisionId is permanently invalid.
            return if self.active.as_ref().is_some_and(|active| {
                active.episode.closure.is_none()
                    && episode_contains_cycle(&active.episode, observation.observed_cycle)
            }) {
                SurvivalGoldJoinOutcome::Pending
            } else {
                SurvivalGoldJoinOutcome::Rejected
            };
        };
        let Some(tag) = treatment.survival_support else {
            return SurvivalGoldJoinOutcome::Rejected;
        };
        if !matches!(
            treatment.disposition,
            DecisionDisposition::Applied | DecisionDisposition::Reverted
        ) || !treatment.authority_eligible
            || tag.action_class != SafeActionClass::InteractionQos
            || tag.context_match_q < 7_500
            || tag.installation_id != installation_id.0
            || tag.installation_id != observation.origin_installation_id
            || !support_matches_projection(
                &tag,
                identity,
                self.generation,
                recurrence.id,
                treatment.proposed_cycle,
            )
            || observation.observed_cycle < treatment.observed_cycle
        {
            return SurvivalGoldJoinOutcome::Rejected;
        }

        let Some(strategy_index) = self
            .strategies
            .iter()
            .position(|strategy| strategy.id == tag.strategy_id)
        else {
            return SurvivalGoldJoinOutcome::Rejected;
        };
        let strategy = &self.strategies[strategy_index];
        if strategy.source_episode_ids.len() != 1
            || strategy.source_episode_ids[0] != tag.source_episode_id
            || tag.source_episode_id == tag.recurrence_episode_id
            || tag.recurrence_episode_id != recurrence.id
            || !strategy
                .steps
                .iter()
                .any(|step| step.action_class == SafeActionClass::InteractionQos)
        {
            return SurvivalGoldJoinOutcome::Rejected;
        }

        if recurrence.closure.is_none() {
            return SurvivalGoldJoinOutcome::Pending;
        }
        let Some(source) = self.episode_by_id(tag.source_episode_id) else {
            return SurvivalGoldJoinOutcome::Rejected;
        };
        if source.closure.is_none() {
            return SurvivalGoldJoinOutcome::Pending;
        }
        if recurrence.closure != Some(EpisodeClosure::Closed)
            || source.closure != Some(EpisodeClosure::Closed)
            || !recurrence.authority_eligible
            || !source.authority_eligible
            || strategy.fingerprint != source.fingerprint
            || fingerprint_match_q(recurrence.fingerprint, strategy.fingerprint) < 7_500
        {
            return SurvivalGoldJoinOutcome::Rejected;
        }
        let (Some(source_summary), Some(recurrence_summary)) =
            (source.recovery_summary, recurrence.recovery_summary)
        else {
            return SurvivalGoldJoinOutcome::Rejected;
        };
        if !clean_authoritative_summary(source_summary)
            || !clean_authoritative_summary(recurrence_summary)
            || recurrence.relapse_count > source.relapse_count
        {
            return SurvivalGoldJoinOutcome::Rejected;
        }
        let (Some(recovery_time_gain_bps), Some(severity_auc_gain_bps), Some(peak_gain_bps)) = (
            positive_gain_bps(
                source_summary.time_to_stable_ms,
                recurrence_summary.time_to_stable_ms,
            ),
            positive_gain_bps(
                source_summary.severity_auc_q_ms,
                recurrence_summary.severity_auc_q_ms,
            ),
            signed_gain_bps(
                u64::from(source_summary.peak_severity_q),
                u64::from(recurrence_summary.peak_severity_q),
            ),
        ) else {
            return SurvivalGoldJoinOutcome::Rejected;
        };
        if recovery_time_gain_bps < SURVIVAL_MIN_RECOVERY_GAIN_BPS
            || severity_auc_gain_bps < SURVIVAL_MIN_RECOVERY_GAIN_BPS
            || peak_gain_bps < -SURVIVAL_MAX_PEAK_REGRESSION_BPS
        {
            return SurvivalGoldJoinOutcome::Rejected;
        }
        if self.strategies.iter().any(|strategy| {
            strategy.component_evidence.iter().any(|evidence| {
                evidence.pair_id == observation.pair_id
                    || evidence.treatment_decision_id == observation.treatment_decision_id
            })
        }) {
            return SurvivalGoldJoinOutcome::Rejected;
        }

        let replication_fingerprint = self
            .pending_evidence
            .iter()
            .find(|pending| pending.candidate.experiment_id() == observation.pair_id)
            .and_then(|pending| pending.candidate.replication_fingerprint())
            .unwrap_or(0);
        let evidence = SurvivalComponentEvidence {
            strategy_id: tag.strategy_id,
            action_class: SafeActionClass::InteractionQos,
            pair_id: observation.pair_id,
            replication_fingerprint,
            treatment_decision_id: observation.treatment_decision_id,
            source_episode_id: tag.source_episode_id,
            recurrence_episode_id: tag.recurrence_episode_id,
            effect_micros: observation.effect_micros,
            recovery_time_gain_bps,
            severity_auc_gain_bps,
            peak_gain_bps,
            validated_cycle: observation.observed_cycle,
        };
        {
            let strategy = self
                .strategies
                .get_mut(strategy_index)
                .expect("located survival strategy");
            push_bounded_vec(
                &mut strategy.component_evidence,
                evidence,
                MAX_SURVIVAL_COMPONENT_EVIDENCE,
            );
        }
        self.refresh_component_authority();
        self.persistence_revision = self.persistence_revision.saturating_add(1);
        SurvivalGoldJoinOutcome::Validated
    }

    /// Capture a C4 candidate against the exact world in which it entered
    /// Survival. This queue is part of the Survival checkpoint so a restart can
    /// prove age/origin rather than silently dropping or rebasing evidence.
    pub fn enqueue_evidence_candidate(
        &mut self,
        candidate: EvidenceCandidate,
        identity: WorldIdentity,
        enqueued_cycle: u64,
    ) -> bool {
        if !candidate_is_judgable(&candidate)
            || enqueued_cycle == 0
            || identity.revision == 0
            || identity.kill_switch
            || identity.sleeping
            || self
                .pending_evidence
                .iter()
                .any(|pending| pending.candidate.evidence_id() == candidate.evidence_id())
        {
            return false;
        }
        if self.pending_evidence.len() >= MAX_PENDING_SURVIVAL_EVIDENCE {
            self.pending_evidence_capacity_rejected_total = self
                .pending_evidence_capacity_rejected_total
                .saturating_add(1);
            if self.pending_evidence_capacity_rejected_ids.len()
                >= MAX_SURVIVAL_EVIDENCE_CAPACITY_REJECTIONS
            {
                self.pending_evidence_capacity_rejected_ids.pop_front();
            }
            self.pending_evidence_capacity_rejected_ids
                .push_back(candidate.evidence_id());
            self.persistence_revision = self.persistence_revision.saturating_add(1);
            return false;
        }
        self.pending_evidence.push_back(PendingSurvivalEvidence {
            candidate,
            identity,
            enqueued_cycle,
            restored: false,
        });
        self.persistence_revision = self.persistence_revision.saturating_add(1);
        true
    }

    /// Evaluate the bounded C4 queue after this cycle's ledger projection and
    /// PairGold join. Hold remains queued; terminal verdicts are removed.
    pub fn evaluate_pending_evidence(
        &mut self,
        world: &WorldStateSnapshot,
    ) -> Vec<SurvivalEvidenceDecision> {
        let pending_count = self.pending_evidence.len();
        let mut terminal = Vec::new();
        let mut changed = false;
        for _ in 0..pending_count {
            let Some(pending) = self.pending_evidence.pop_front() else {
                break;
            };
            let candidate = &pending.candidate;
            let same_authority = pending.identity.shares_authority_with(world.identity);
            let matching_component = self.strategies.iter().any(|strategy| {
                strategy
                    .component_evidence
                    .iter()
                    .any(|evidence| evidence.pair_id == candidate.experiment_id())
            });
            let replication_fingerprint = candidate.replication_fingerprint().unwrap_or(0);
            let mut replicated_pairs = Vec::with_capacity(2);
            if replication_fingerprint != 0 {
                for evidence in self
                    .strategies
                    .iter()
                    .flat_map(|strategy| strategy.component_evidence.iter())
                    .filter(|evidence| evidence.replication_fingerprint == replication_fingerprint)
                {
                    if !replicated_pairs.contains(&evidence.pair_id) {
                        replicated_pairs.push(evidence.pair_id);
                    }
                }
            }
            let independent_replications = replicated_pairs.len().min(u32::MAX as usize) as u32;
            let repeated_success = independent_replications >= 2;
            let regression_detected =
                self.health_regression_this_cycle || candidate.contradictions() > 0;
            let pair_terminally_rejected = self
                .rejected_pair_gold_ids
                .contains(&candidate.experiment_id());
            let verdict_kind = if !candidate_is_judgable(candidate) || !same_authority {
                SurvivalEvidenceVerdictKind::Reject
            } else if matching_component && regression_detected {
                SurvivalEvidenceVerdictKind::Contradict
            } else if matching_component && repeated_success {
                SurvivalEvidenceVerdictKind::Promote
            } else if pair_terminally_rejected {
                // PairGold and EvidenceCandidate are asynchronous products of
                // the same Lab comparison. A terminal PairGold rejection is a
                // terminal answer for that exact candidate too; keeping it in
                // Hold forever only converts a known rejection into capacity
                // churn.
                SurvivalEvidenceVerdictKind::Reject
            } else if regression_detected {
                SurvivalEvidenceVerdictKind::Contradict
            } else {
                SurvivalEvidenceVerdictKind::Hold
            };
            let verdict = SurvivalVerdict {
                evidence_id: candidate.evidence_id(),
                survives_restart: pending.restored,
                survives_context_change: same_authority,
                repeated_success,
                independent_replications,
                regression_detected,
                confidence_delta: match verdict_kind {
                    SurvivalEvidenceVerdictKind::Promote => 0.10,
                    SurvivalEvidenceVerdictKind::Contradict => -0.25,
                    SurvivalEvidenceVerdictKind::Reject => -0.10,
                    SurvivalEvidenceVerdictKind::Hold => 0.0,
                },
                verdict: verdict_kind,
            };
            if verdict_kind == SurvivalEvidenceVerdictKind::Hold {
                self.pending_evidence.push_back(pending);
            } else {
                terminal.push(SurvivalEvidenceDecision {
                    candidate: pending.candidate,
                    verdict,
                });
                changed = true;
            }
        }
        if changed {
            self.persistence_revision = self.persistence_revision.saturating_add(1);
        }
        terminal
    }

    pub fn pending_evidence_len(&self) -> usize {
        self.pending_evidence.len()
    }

    pub fn pending_evidence_capacity_rejected_total(&self) -> u64 {
        self.pending_evidence_capacity_rejected_total
    }

    pub fn pending_evidence_capacity_rejected_ids(&self) -> Vec<EvidenceId> {
        self.pending_evidence_capacity_rejected_ids
            .iter()
            .copied()
            .collect()
    }

    pub fn accepts_result(&self, identity: WorldIdentity, generation: u64) -> bool {
        self.generation == generation && self.current_identity == Some(identity)
    }

    /// Attaches bounded model context only to the exact live incident that
    /// produced it. This stores advisory numeric evidence; it does not make an
    /// action, change readiness, or grant authority.
    pub fn attach_model_advice(&mut self, advice: SurvivalModelAdvice) -> bool {
        let Some(advice) = advice.sanitize() else {
            self.rejected_stale_results = self.rejected_stale_results.saturating_add(1);
            return false;
        };
        if !self.accepts_result(advice.identity, advice.generation) {
            self.rejected_stale_results = self.rejected_stale_results.saturating_add(1);
            return false;
        }
        let Some(active) = self.active.as_mut() else {
            self.rejected_stale_results = self.rejected_stale_results.saturating_add(1);
            return false;
        };
        let latest_mono_ms = active
            .episode
            .frames
            .last()
            .map(|frame| frame.monotonic_ms)
            .unwrap_or(active.episode.started_mono_ms);
        let capture_valid = advice.episode_id == active.episode.id
            && advice.captured_cycle >= active.episode.incident_started_cycle
            && advice.captured_cycle <= active.episode.last_observed_cycle
            && advice.captured_mono_ms >= active.episode.started_mono_ms
            && advice.captured_mono_ms <= latest_mono_ms
            && advice.peak_severity_q <= active.episode.peak_severity_q;
        if !capture_valid {
            self.rejected_stale_results = self.rejected_stale_results.saturating_add(1);
            return false;
        }
        let should_replace = active.episode.model_advice.as_ref().is_none_or(|previous| {
            (advice.captured_cycle, advice.captured_mono_ms)
                > (previous.captured_cycle, previous.captured_mono_ms)
                || advice.peak_severity_q > previous.peak_severity_q
        });
        if !should_replace {
            self.rejected_stale_results = self.rejected_stale_results.saturating_add(1);
            return false;
        }
        active.episode.model_advice = Some(advice);
        self.persistence_revision = self.persistence_revision.saturating_add(1);
        true
    }

    pub fn simulate_closed_episode(
        &mut self,
        identity: WorldIdentity,
        generation: u64,
        episode_id: u64,
        candidates: &[StrategyStep],
    ) -> Option<SurvivalStrategy> {
        if !self.accepts_result(identity, generation) || self.in_flight_simulation.is_some() {
            self.rejected_stale_results = self.rejected_stale_results.saturating_add(1);
            return None;
        }
        let episode = self
            .episodes
            .iter()
            .find(|episode| episode.id == episode_id && episode.closure.is_some())?
            .clone();
        if episode.closure != Some(EpisodeClosure::Closed) {
            return None;
        }
        self.pending_simulation = Some(PendingSimulation { identity, episode });
        let captured_mono_ms = self
            .pending_simulation
            .as_ref()
            .and_then(|pending| pending.episode.closed_mono_ms)
            .unwrap_or(0);
        let request = self.take_simulation_request_for_identity(
            identity,
            identity.kill_switch,
            identity.sleeping,
            captured_mono_ms,
            u64::MAX,
            candidates,
        )?;
        let result = simulate_request(&request);
        if !self.accept_simulation_result_for_identity(
            identity,
            false,
            false,
            captured_mono_ms,
            result,
        ) {
            return None;
        }
        self.strategies.back().cloned()
    }

    /// Takes the sole optional simulation slot. A daemon caller supplies its
    /// monotonic capture/deadline and submits the returned value to a worker.
    pub fn take_simulation_request(
        &mut self,
        world: &WorldStateSnapshot,
        captured_mono_ms: u64,
        deadline_mono_ms: u64,
        candidates: &[StrategyStep],
    ) -> Option<SurvivalSimulationRequest> {
        self.take_simulation_request_for_identity(
            world.identity,
            world.identity.kill_switch,
            world.identity.sleeping,
            captured_mono_ms,
            deadline_mono_ms,
            candidates,
        )
    }

    /// Accepts only the deterministic result for the engine's current
    /// in-flight request. Acceptance creates a Bronze advisory strategy, not
    /// an action or any stronger evidence tier.
    pub fn accept_simulation_result(
        &mut self,
        world: &WorldStateSnapshot,
        monotonic_ms: u64,
        result: SurvivalSimulationResult,
    ) -> bool {
        self.accept_simulation_result_for_identity(
            world.identity,
            world.identity.kill_switch,
            world.identity.sleeping,
            monotonic_ms,
            result,
        )
    }

    /// Bounded receipt validation for results computed by the worker's oracle.
    pub fn accept_verified_simulation(
        &mut self,
        world: &WorldStateSnapshot,
        monotonic_ms: u64,
        verified: VerifiedSurvivalSimulation,
    ) -> bool {
        if self.in_flight_simulation.as_ref() != Some(&verified.request) {
            self.rejected_stale_results = self.rejected_stale_results.saturating_add(1);
            return false;
        }
        self.accept_checked_simulation_result(
            world.identity,
            world.identity.kill_switch,
            world.identity.sleeping,
            monotonic_ms,
            verified.result,
            true,
        )
    }

    pub fn advisory_prearm_intent(
        &self,
        world: &WorldStateSnapshot,
        signals: &[IncidentSignal],
    ) -> Option<SurvivalStrategyIntent> {
        self.advisory_prearm_intent_when_ready(
            world,
            signals,
            self.readiness == SurvivalReadiness::Prearm,
        )
    }

    fn advisory_prearm_intent_when_ready(
        &self,
        world: &WorldStateSnapshot,
        signals: &[IncidentSignal],
        prearm_ready: bool,
    ) -> Option<SurvivalStrategyIntent> {
        if !prearm_ready || world.identity.kill_switch || world.identity.sleeping {
            return None;
        }
        let current_kind = aggregate_kind(signals)?;
        let current = IncidentFingerprint {
            kind: current_kind,
            workload_hash: world.identity.workload_id,
            feature_digest_q: feature_digest(world),
        };
        let recurrence_episode_id = self.active.as_ref()?.episode.id;
        let strategy = self
            .strategies
            .iter()
            .filter(|strategy| {
                strategy.bronze_advisory && strategy.readiness == SurvivalReadiness::Shadow
            })
            .filter_map(|strategy| {
                let match_q = fingerprint_match_q(current, strategy.fingerprint);
                (match_q >= 7_500).then_some((match_q, strategy))
            })
            .max_by_key(|(match_q, strategy)| (*match_q, strategy.id))?;
        Some(SurvivalStrategyIntent {
            strategy_id: strategy.1.id,
            generation: self.generation,
            identity: world.identity,
            context_match_q: strategy.0,
            source_episode_id: (strategy.1.source_episode_ids.len() == 1)
                .then_some(strategy.1.source_episode_ids[0]),
            recurrence_episode_id,
            strategy_uncertainty_q: strategy.1.uncertainty_q,
            permitted_steps: strategy.1.steps.clone(),
            bronze_advisory: true,
        })
    }

    pub fn persisted_state(&self) -> SurvivalEvolutionPersisted {
        SurvivalEvolutionPersisted {
            schema_version: SURVIVAL_SCHEMA_VERSION,
            origin: InstallationId::UNKNOWN,
            capability_revision: 0,
            context_schema_version: 0,
            episodes: self.episodes.iter().cloned().collect(),
            strategies: self.strategies.iter().cloned().collect(),
            pending_evidence: self.pending_evidence.iter().cloned().collect(),
            rejected_pair_gold_ids: self.rejected_pair_gold_ids.iter().copied().collect(),
            pending_evidence_capacity_rejected_total: self.pending_evidence_capacity_rejected_total,
            pending_evidence_capacity_rejected_ids: self
                .pending_evidence_capacity_rejected_ids
                .iter()
                .copied()
                .collect(),
        }
    }

    pub fn persisted_state_for(
        &self,
        origin: InstallationId,
        capability_revision: u64,
    ) -> SurvivalEvolutionPersisted {
        let mut state = self.persisted_state();
        state.origin = origin;
        state.capability_revision = capability_revision;
        state.context_schema_version = SURVIVAL_CONTEXT_SCHEMA_VERSION;
        state
    }

    pub fn persistence_revision(&self) -> u64 {
        self.persistence_revision
    }

    pub fn current_identity(&self) -> Option<WorldIdentity> {
        self.current_identity
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn active_episode(&self) -> Option<&SurvivalEpisode> {
        self.active.as_ref().map(|active| &active.episode)
    }

    pub fn episodes(&self) -> &VecDeque<SurvivalEpisode> {
        &self.episodes
    }

    pub fn strategies(&self) -> &VecDeque<SurvivalStrategy> {
        &self.strategies
    }

    pub fn prehistory_len(&self) -> usize {
        self.prehistory.len()
    }

    pub fn status(&self) -> SurvivalEvolutionStatus {
        let validated_components_total = self
            .strategies
            .iter()
            .map(|strategy| strategy.component_evidence.len() as u64)
            .sum();
        let whole_strategy_gold_total = self
            .strategies
            .iter()
            .filter(|strategy| strategy.whole_strategy_gold)
            .count() as u64;
        SurvivalEvolutionStatus {
            associative_shadow: self.associative_shadow.status(),
            lifecycle: self.lifecycle,
            readiness: self.readiness,
            generation: self.generation,
            active_frames: self
                .active
                .as_ref()
                .map(|active| active.episode.frames.len())
                .unwrap_or(0),
            retained_episodes: self.episodes.len(),
            retained_strategies: self.strategies.len(),
            simulations_completed: self.simulations_completed,
            rejected_stale_results: self.rejected_stale_results,
            work_requests_unobserved_world: self.work_requests_unobserved_world,
            work_requests_no_pending: self.work_requests_no_pending,
            dropped_optional_work: self.dropped_optional_work,
            dropped_signals: self.dropped_signals,
            last_closure: self.last_closure,
            blocker: self.blocker,
            last_observed_cycle: self.last_observed_cycle,
            source_availability: self.source_availability,
            prearm_intents_total: self.prearm_intents_total,
            prearm_would_apply_total: self.prearm_would_apply_total,
            prearm_applied_total: self.prearm_applied_total,
            prearm_rejected_total: self.prearm_rejected_total,
            health_regressions_total: self.health_regressions_total,
            recovery_summaries_total: self.recovery_summaries_total,
            last_recovery_summary: self.last_recovery_summary,
            validated_components_total,
            whole_strategy_gold_total,
        }
    }

    pub fn health_regression_this_cycle(&self) -> bool {
        self.health_regression_this_cycle
    }

    /// Shadow forecasts cannot modify readiness, strategies, or prearm intents.
    pub fn observe_associative_shadow(
        &mut self,
        world: &WorldStateSnapshot,
        monotonic_ms: u64,
        sources: SurvivalSourceAvailability,
        signals: &[IncidentSignal],
    ) {
        let mut incident = false;
        let mut fresh = sources.memory && sources.stutter;
        for signal in signals
            .iter()
            .filter(|signal| matches!(signal.kind, IncidentKind::Memory | IncidentKind::Stutter))
        {
            let valid = signal.validate().is_ok()
                && signal.observed_mono_ms <= monotonic_ms
                && monotonic_ms - signal.observed_mono_ms <= 5_000;
            fresh &= valid;
            incident |= valid;
        }
        self.associative_shadow
            .observe(world, monotonic_ms, fresh, incident);
    }

    pub fn simulation_status(&self) -> SimulationStatus {
        self.simulation_status
    }

    /// Runtime-only observability. The caller supplies only a cycle ordinal,
    /// numeric availability flags, and a closed blocker classification.
    pub fn record_observation_metadata(
        &mut self,
        cycle: u64,
        sources: SurvivalSourceAvailability,
        blocker: SurvivalBlocker,
    ) {
        self.last_observed_cycle = cycle;
        self.source_availability = sources;
        self.blocker = blocker;
    }

    pub fn record_prearm_scheduler_outcome(
        &mut self,
        would_apply: u64,
        applied: u64,
        rejected: u64,
    ) {
        self.prearm_would_apply_total = self.prearm_would_apply_total.saturating_add(would_apply);
        self.prearm_applied_total = self.prearm_applied_total.saturating_add(applied);
        self.prearm_rejected_total = self.prearm_rejected_total.saturating_add(rejected);
    }

    pub fn pending_simulation_episode_id(&self) -> Option<u64> {
        self.pending_simulation
            .as_ref()
            .map(|pending| pending.episode.id)
    }

    pub fn has_in_flight_simulation(&self) -> bool {
        self.in_flight_simulation.is_some()
    }

    /// Releases optional work that was admitted but could not be submitted or
    /// became unsafe before a worker result arrived. The closed episode stays
    /// as the latest pending request for a later, real permit.
    pub fn cancel_in_flight_simulation(&mut self) {
        if let Some(request) = self.in_flight_simulation.take() {
            self.pending_simulation = Some(PendingSimulation {
                identity: request.identity,
                episode: request.episode,
            });
            self.dropped_optional_work = self.dropped_optional_work.saturating_add(1);
        }
    }

    /// Record what a simulation concluded about one episode, so a restart does
    /// not ask the same question again.
    fn mark_episode_simulated(&mut self, episode_id: u64, outcome: EpisodeSimulationOutcome) {
        if let Some(episode) = self
            .episodes
            .iter_mut()
            .find(|episode| episode.id == episode_id)
        {
            episode.simulation_outcome = outcome;
            self.persistence_revision = self.persistence_revision.saturating_add(1);
        }
    }

    /// Re-select the work a restart lost.
    ///
    /// Episodes persist; the selection of which one to simulate did not. It
    /// lives in `pending_simulation`, a runtime field that comes back `None`,
    /// so after a restart the engine held every closed scar and offered none.
    ///
    /// The choice is the most recent closed episode still marked `Pending` —
    /// most recent because a newer incident describes the machine as it is now,
    /// and one at a time because the permit budget is one at a time. The
    /// historical identity is gone with the previous process, so the episode is
    /// re-offered under today's identity; the origin and censoring rules that
    /// keep an incompatible episode descriptive are unchanged and still apply.
    fn episode_is_compatible(
        &self,
        episode: &SurvivalEpisode,
        historical: WorldIdentity,
        current: WorldIdentity,
    ) -> bool {
        if let Some((_, capability)) = self
            .restored_local_episodes
            .iter()
            .find(|(id, _)| *id == episode.id)
        {
            return *capability != 0 && *capability == current.capability_revision;
        }
        historical.shares_authority_with(current)
    }

    fn reselect_pending_simulation(&mut self, identity: WorldIdentity) -> bool {
        if self.pending_simulation.is_some() {
            return true;
        }
        let Some(episode) = self
            .episodes
            .iter()
            .rev()
            .find(|episode| {
                episode.closure == Some(EpisodeClosure::Closed)
                    && episode.simulation_outcome == EpisodeSimulationOutcome::Pending
                    && self.episode_is_compatible(
                        episode,
                        episode.closed_identity.unwrap_or(identity),
                        identity,
                    )
            })
            .cloned()
        else {
            return false;
        };
        // Provenance comes from the scar, not from the cycle that noticed it.
        // Stamping the current identity here would make the authority check at
        // permit time compare the current world to itself.
        let identity = episode.closed_identity.unwrap_or(identity);
        self.pending_simulation = Some(PendingSimulation { identity, episode });
        true
    }

    fn take_simulation_request_for_identity(
        &mut self,
        identity: WorldIdentity,
        kill_switch: bool,
        sleeping: bool,
        captured_mono_ms: u64,
        deadline_mono_ms: u64,
        candidates: &[StrategyStep],
    ) -> Option<SurvivalSimulationRequest> {
        if kill_switch {
            self.invalidate(CensorReason::KillSwitch);
            return None;
        }
        if sleeping {
            self.invalidate(CensorReason::Sleep);
            return None;
        }
        // Only the identity check belongs here. Being mid-episode was checked
        // alongside it as though the two were one fact, and they are not: a
        // scar that has already closed is work that already exists, and a
        // newer, unrelated incident does not unclose it. Production spent four
        // hours in `recovering`, declined 1,136 requests and completed one
        // simulation on the strength of that conflation.
        //
        // Whether simulating is *safe* right now is decided by the daemon,
        // with guards this flag never approximated: speculation allowed,
        // profile matched, no kill switch, not sleeping, pressure fresh and
        // under 0.70, p95 under 75ms, thermal headroom. None is relaxed here.
        // The episode's own closure is still required further down.
        if self.current_identity != Some(identity) {
            self.work_requests_unobserved_world =
                self.work_requests_unobserved_world.saturating_add(1);
            return None;
        }
        if self
            .in_flight_simulation
            .as_ref()
            .is_some_and(|request| captured_mono_ms > request.deadline_mono_ms)
        {
            self.in_flight_simulation = None;
            self.rejected_stale_results = self.rejected_stale_results.saturating_add(1);
        }
        if self.in_flight_simulation.is_some() {
            return None;
        }
        if deadline_mono_ms < captured_mono_ms {
            self.dropped_optional_work = self.dropped_optional_work.saturating_add(1);
            return None;
        }
        // A restart clears the selection but keeps the scars; re-select before
        // concluding there is nothing to do.
        self.reselect_pending_simulation(identity);
        let Some(pending) = self.pending_simulation.take() else {
            // Nothing closed is waiting. Silent until now, and it is the most
            // likely answer for a learner that never learns.
            self.work_requests_no_pending = self.work_requests_no_pending.saturating_add(1);
            return None;
        };
        // Archive compatibility is separate from live execution freshness.
        // A contextual restore may cross daemon epochs; results below still
        // have to match this newly issued request and its live authority.
        if !self.episode_is_compatible(&pending.episode, pending.identity, identity)
            || pending.episode.closure != Some(EpisodeClosure::Closed)
        {
            self.dropped_optional_work = self.dropped_optional_work.saturating_add(1);
            return None;
        }
        let candidates = bounded_candidates(candidates);
        if candidates.is_empty() {
            self.dropped_optional_work = self.dropped_optional_work.saturating_add(1);
            return None;
        }
        let model_advice = pending.episode.model_advice.clone();
        let advice_digest = model_advice.as_ref().map_or(0, SurvivalModelAdvice::digest);
        let available_source_mask = model_advice
            .as_ref()
            .map_or(0, |advice| advice.available_source_mask);
        let request = SurvivalSimulationRequest {
            identity,
            generation: self.generation,
            episode: pending.episode,
            captured_mono_ms,
            deadline_mono_ms,
            candidates,
            model_advice,
            advice_digest,
            available_source_mask,
        };
        self.simulation_status.explored_candidates = request.candidates.len();
        self.in_flight_simulation = Some(request.clone());
        Some(request)
    }

    fn accept_simulation_result_for_identity(
        &mut self,
        identity: WorldIdentity,
        kill_switch: bool,
        sleeping: bool,
        monotonic_ms: u64,
        result: SurvivalSimulationResult,
    ) -> bool {
        self.accept_checked_simulation_result(
            identity,
            kill_switch,
            sleeping,
            monotonic_ms,
            result,
            false,
        )
    }

    fn accept_checked_simulation_result(
        &mut self,
        identity: WorldIdentity,
        kill_switch: bool,
        sleeping: bool,
        monotonic_ms: u64,
        result: SurvivalSimulationResult,
        oracle_verified: bool,
    ) -> bool {
        if kill_switch
            || sleeping
            || matches!(
                self.lifecycle,
                SurvivalLifecycle::Active | SurvivalLifecycle::Recovering
            )
        {
            self.in_flight_simulation = None;
            self.rejected_stale_results = self.rejected_stale_results.saturating_add(1);
            return false;
        }
        let Some(request) = self.in_flight_simulation.take() else {
            self.rejected_stale_results = self.rejected_stale_results.saturating_add(1);
            return false;
        };
        // Clamped, so a worker can neither claim to have finished before it
        // started nor after its result was delivered.
        let completed_mono_ms = result
            .completed_mono_ms
            .clamp(request.captured_mono_ms, monotonic_ms);
        if completed_mono_ms > request.deadline_mono_ms
            || !request
                .identity
                .accepts_recent_result_for(identity, MAX_SIMULATION_RESULT_AGE_REVISIONS)
            || request.generation != self.generation
            || result.identity != request.identity
            || result.generation != request.generation
            || result.episode_id != request.episode.id
            || result.captured_mono_ms != request.captured_mono_ms
            || result.deadline_mono_ms != request.deadline_mono_ms
            || result.advice_digest != request.advice_digest
            || result.available_source_mask != request.available_source_mask
            || result.consumed_source_mask & !request.available_source_mask != 0
            || result.decisive_source_mask & !request.available_source_mask != 0
        {
            self.rejected_stale_results = self.rejected_stale_results.saturating_add(1);
            return false;
        }
        if !oracle_verified {
            let mut expected = simulate_request(&request);
            // `simulate_request` is deterministic in the request, so it cannot
            // reproduce a wall-clock reading. The completion time is metadata
            // about when the answer arrived, not part of the answer; it is
            // validated by the clamped budget check above, not by this comparison.
            expected.completed_mono_ms = result.completed_mono_ms;
            if result != expected {
                self.dropped_optional_work = self.dropped_optional_work.saturating_add(1);
                return false;
            }
        }
        if result.steps.is_empty() {
            // The search ran and found nothing worth advising. That is an
            // answer, not a failure, and recording it is what stops the episode
            // being re-offered on every boot for as long as it is retained.
            self.mark_episode_simulated(
                request.episode.id,
                EpisodeSimulationOutcome::NoViableCandidate,
            );
            self.dropped_optional_work = self.dropped_optional_work.saturating_add(1);
            return false;
        }
        let strategy = SurvivalStrategy {
            id: self.next_strategy_id,
            source_episode_ids: vec![request.episode.id],
            fingerprint: request.episode.fingerprint,
            steps: result.steps,
            predicted_outcome_q: result.predicted_outcome_q,
            uncertainty_q: result.uncertainty_q,
            family: ActuatorFamily::Coordinated,
            readiness: SurvivalReadiness::Shadow,
            bronze_advisory: true,
            component_evidence: Vec::new(),
            whole_strategy_gold: false,
        };
        self.next_strategy_id = self.next_strategy_id.saturating_add(1).max(1);
        push_bounded(&mut self.strategies, strategy, MAX_STRATEGIES);
        self.mark_episode_simulated(
            request.episode.id,
            EpisodeSimulationOutcome::StrategyGenerated,
        );
        self.simulations_completed = self.simulations_completed.saturating_add(1);
        self.persistence_revision = self.persistence_revision.saturating_add(1);
        true
    }

    fn valid_signals(
        &mut self,
        monotonic_ms: u64,
        signals: &[IncidentSignal],
    ) -> Vec<IncidentSignal> {
        let mut valid: Vec<_> = signals
            .iter()
            .filter(|signal| signal.observed_mono_ms <= monotonic_ms && signal.validate().is_ok())
            .cloned()
            .collect();
        self.dropped_signals = self
            .dropped_signals
            .saturating_add((signals.len().saturating_sub(valid.len())) as u64);
        valid.sort_by_key(|signal| (signal.kind, signal.source_hash, signal.observed_mono_ms));
        valid.dedup_by_key(|signal| (signal.kind, signal.source_hash));
        valid
    }

    fn observe_incident(
        &mut self,
        world: &WorldStateSnapshot,
        cycle: u64,
        monotonic_ms: u64,
        frame: SurvivalFrame,
        signals: &[IncidentSignal],
    ) {
        if let Some(active) = self.active.as_mut() {
            if active.episode.recovery_started_mono_ms.take().is_some() {
                active.episode.relapse_count = active.episode.relapse_count.saturating_add(1);
            }
            active.episode.last_observed_cycle = cycle;
            active.episode.fingerprint.kind = merge_kind(
                active.episode.fingerprint.kind,
                aggregate_kind(signals).unwrap(),
            );
            active.episode.peak_severity_q =
                active.episode.peak_severity_q.max(frame.peak_severity_q);
            push_bounded_vec(&mut active.episode.frames, frame, MAX_FRAMES);
            self.lifecycle = SurvivalLifecycle::Active;
            return;
        }

        let fingerprint = IncidentFingerprint {
            kind: aggregate_kind(signals).unwrap(),
            workload_hash: world.identity.workload_id,
            feature_digest_q: feature_digest(world),
        };
        let mut frames: Vec<_> = self.prehistory.iter().cloned().collect();
        push_bounded_vec(&mut frames, frame, MAX_FRAMES);
        let episode = SurvivalEpisode {
            closed_identity: None,
            id: self.next_episode_id,
            fingerprint,
            capture_started_cycle: frames
                .iter()
                .map(|frame| frame.capture_cycle)
                .min()
                .unwrap_or(cycle),
            incident_started_cycle: cycle,
            last_observed_cycle: cycle,
            closed_cycle: None,
            authority_eligible: !self.health_regression_this_cycle,
            health_at_start: self.last_health,
            health_at_close: None,
            recovery_started_mono_ms: None,
            relapse_count: 0,
            started_mono_ms: monotonic_ms,
            closed_mono_ms: None,
            peak_severity_q: frames
                .iter()
                .map(|frame| frame.peak_severity_q)
                .max()
                .unwrap_or(0),
            frames,
            decisions: Vec::new(),
            model_advice: None,
            recovery_summary: None,
            closure: None,
            simulation_outcome: EpisodeSimulationOutcome::Pending,
        };
        self.next_episode_id = self.next_episode_id.saturating_add(1).max(1);
        self.active = Some(ActiveEpisode { episode });
        self.lifecycle = SurvivalLifecycle::Active;
    }

    fn observe_stable(&mut self, cycle: u64, monotonic_ms: u64, p95_ms: f32) {
        if let Some(active) = self.active.as_mut() {
            active.episode.last_observed_cycle = cycle;
            let started = *active
                .episode
                .recovery_started_mono_ms
                .get_or_insert(monotonic_ms);
            self.lifecycle = SurvivalLifecycle::Recovering;
            if monotonic_ms.saturating_sub(started) >= RECOVERY_MS {
                self.close_active(monotonic_ms, cycle, EpisodeClosure::Closed);
            }
            return;
        }

        self.lifecycle = SurvivalLifecycle::Idle;
        self.observe_healthy(monotonic_ms, p95_ms);
    }

    fn observe_healthy(&mut self, monotonic_ms: u64, p95_ms: f32) {
        if !p95_ms.is_finite() || !(0.0..HEALTHY_P95_LIMIT_MS).contains(&p95_ms) {
            self.reset_healthy_window();
            return;
        }
        let baseline = self.healthy_baseline_p95_ms.get_or_insert(p95_ms);
        if p95_ms > *baseline * MAX_P95_REGRESSION_RATIO {
            self.reset_healthy_window();
            return;
        }
        self.consecutive_healthy_cycles = self.consecutive_healthy_cycles.saturating_add(1);
        self.healthy_started_mono_ms.get_or_insert(monotonic_ms);
        if self.consecutive_healthy_cycles >= HEALTHY_CYCLES_REQUIRED
            && monotonic_ms.saturating_sub(self.healthy_started_mono_ms.unwrap_or(monotonic_ms))
                >= HEALTHY_DURATION_MS
        {
            self.readiness = SurvivalReadiness::Prearm;
        }
    }

    fn observe_health(&mut self, health: Option<SurvivalHealthSnapshot>) {
        self.health_regression_this_cycle = false;
        if self.blocker == SurvivalBlocker::HealthRegression {
            self.blocker = SurvivalBlocker::ShadowWarmup;
        }
        let Some(health) = health else {
            return;
        };
        let Some(previous) = self.last_health else {
            self.last_health = Some(health);
            return;
        };
        if health_counter_decreased(health, previous) {
            // Counter resets occur across restarts and cannot be evidence that
            // a recovery improved. Rebuild warmup without invalidating the
            // still-descriptive incident itself.
            self.last_health = Some(health);
            self.active_prearm_intent = None;
            self.reset_healthy_window();
            return;
        }
        self.last_health = Some(health);
        if !health_counter_increased(health, previous) {
            return;
        }

        self.health_regression_this_cycle = true;
        self.health_regressions_total = self.health_regressions_total.saturating_add(1);
        self.active_prearm_intent = None;
        self.reset_healthy_window();
        self.blocker = SurvivalBlocker::HealthRegression;
        if let Some(active) = self.active.as_mut() {
            active.episode.authority_eligible = false;
            for decision in &mut active.episode.decisions {
                decision.authority_eligible = false;
            }
            self.persistence_revision = self.persistence_revision.saturating_add(1);
        }
    }

    fn reset_healthy_window(&mut self) {
        self.consecutive_healthy_cycles = 0;
        self.healthy_started_mono_ms = None;
        self.healthy_baseline_p95_ms = None;
        self.readiness = SurvivalReadiness::Shadow;
    }

    fn active_timeout_elapsed(&self, monotonic_ms: u64) -> bool {
        self.active.as_ref().is_some_and(|active| {
            monotonic_ms.saturating_sub(active.episode.started_mono_ms) >= INCIDENT_TIMEOUT_MS
        })
    }

    fn close_active(&mut self, monotonic_ms: u64, cycle: u64, closure: EpisodeClosure) {
        let Some(mut active) = self.active.take() else {
            return;
        };
        self.active_prearm_intent = None;
        active.episode.closed_mono_ms = Some(monotonic_ms.max(active.episode.started_mono_ms));
        active.episode.closed_cycle = Some(cycle.max(active.episode.incident_started_cycle));
        active.episode.last_observed_cycle = active
            .episode
            .last_observed_cycle
            .max(active.episode.closed_cycle.unwrap_or(cycle));
        active.episode.closure = Some(closure);
        active.episode.closed_identity = self.current_identity;
        active.episode.health_at_close = self.last_health;
        active.episode.recovery_summary = SurvivalRecoverySummary::from_episode(&active.episode);
        if let Some(summary) = active.episode.recovery_summary {
            self.recovery_summaries_total = self.recovery_summaries_total.saturating_add(1);
            self.last_recovery_summary = Some(summary);
        }
        self.last_closure = Some(closure);
        if closure == EpisodeClosure::Closed {
            if let Some(identity) = self.current_identity {
                self.pending_simulation = Some(PendingSimulation {
                    identity,
                    episode: active.episode.clone(),
                });
            }
        }
        push_bounded(&mut self.episodes, active.episode, MAX_EPISODES);
        self.persistence_revision = self.persistence_revision.saturating_add(1);
        self.lifecycle = SurvivalLifecycle::Idle;
    }

    fn push_prehistory(&mut self, frame: SurvivalFrame) {
        let monotonic_ms = frame.monotonic_ms;
        push_bounded(&mut self.prehistory, frame, MAX_FRAMES);
        while self
            .prehistory
            .front()
            .is_some_and(|oldest| monotonic_ms.saturating_sub(oldest.monotonic_ms) > PREHISTORY_MS)
        {
            self.prehistory.pop_front();
        }
    }

    fn observation(&self, prearm_intent: Option<SurvivalStrategyIntent>) -> SurvivalObservation {
        SurvivalObservation {
            status: self.status(),
            prearm_intent,
        }
    }

    fn episode_locations_for_cycle(&self, observed_cycle: u64) -> Vec<EpisodeLocation> {
        let mut locations = Vec::with_capacity(2);
        if self
            .active
            .as_ref()
            .is_some_and(|active| episode_contains_cycle(&active.episode, observed_cycle))
        {
            locations.push(EpisodeLocation::Active);
        }
        locations.extend(
            self.episodes
                .iter()
                .enumerate()
                .filter_map(|(index, episode)| {
                    episode_contains_cycle(episode, observed_cycle)
                        .then_some(EpisodeLocation::Closed(index))
                }),
        );
        locations
    }

    fn has_projected_decision(&self, decision_id: DecisionId) -> bool {
        self.active.as_ref().is_some_and(|active| {
            active
                .episode
                .decisions
                .iter()
                .any(|decision| decision.decision_id == decision_id)
        }) || self.episodes.iter().any(|episode| {
            episode
                .decisions
                .iter()
                .any(|decision| decision.decision_id == decision_id)
        })
    }

    fn episode_by_id(&self, episode_id: u64) -> Option<SurvivalEpisode> {
        self.active
            .as_ref()
            .map(|active| &active.episode)
            .into_iter()
            .chain(self.episodes.iter())
            .find(|episode| episode.id == episode_id)
            .cloned()
    }

    fn projected_decision_with_episode(
        &self,
        decision_id: DecisionId,
    ) -> Option<(SurvivalEpisode, ProjectedDecision)> {
        self.active
            .as_ref()
            .map(|active| &active.episode)
            .into_iter()
            .chain(self.episodes.iter())
            .find_map(|episode| {
                episode
                    .decisions
                    .iter()
                    .find(|decision| decision.decision_id == decision_id)
                    .cloned()
                    .map(|decision| (episode.clone(), decision))
            })
    }
}

fn authoritative_context_boundary(
    previous: WorldIdentity,
    current: WorldIdentity,
) -> Option<CensorReason> {
    if previous.daemon_epoch != current.daemon_epoch {
        Some(CensorReason::DaemonBoundary)
    } else if previous.capability_revision != current.capability_revision {
        Some(CensorReason::CapabilityBoundary)
    } else if previous.session_revision != current.session_revision {
        Some(CensorReason::SessionBoundary)
    } else {
        None
    }
}

fn append_decisions(target: &mut Vec<ProjectedDecision>, incoming: Vec<ProjectedDecision>) -> bool {
    let mut changed = false;
    for decision in incoming {
        if target
            .iter()
            .all(|existing| existing.decision_id != decision.decision_id)
        {
            target.push(decision);
            changed = true;
        }
    }
    target.sort_by_key(|decision| (decision.observed_cycle, decision.decision_id));
    target.dedup_by_key(|decision| decision.decision_id);
    if target.len() > MAX_DECISIONS_PER_EPISODE {
        let start = target.len() - MAX_DECISIONS_PER_EPISODE;
        target.drain(..start);
    }
    changed
}

fn decision_cycles_valid(proposed_cycle: u64, observed_cycle: u64, current_cycle: u64) -> bool {
    proposed_cycle != 0
        && observed_cycle != 0
        && observed_cycle >= proposed_cycle
        && observed_cycle <= current_cycle
}

fn survival_support_structurally_valid(support: &SurvivalSupportTag) -> bool {
    support.installation_id != 0
        && support.daemon_epoch != 0
        && support.capability_revision != 0
        && support.session_revision != 0
        && support.generation != 0
        && support.strategy_id != 0
        && support.source_episode_id != 0
        && support.recurrence_episode_id != 0
        && support.advised_cycle != 0
        && support.valid_through_cycle >= support.advised_cycle
        && support.context_match_q <= 10_000
        && support.strategy_uncertainty_q <= 10_000
}

fn support_matches_projection(
    support: &SurvivalSupportTag,
    identity: WorldIdentity,
    generation: u64,
    recurrence_episode_id: u64,
    proposed_cycle: u64,
) -> bool {
    survival_support_structurally_valid(support)
        && support.daemon_epoch == identity.daemon_epoch
        && support.capability_revision == identity.capability_revision
        && support.session_revision == identity.session_revision
        && support.generation == generation
        && support.recurrence_episode_id == recurrence_episode_id
        && support.context_match_q >= 7_500
        && support.advised_cycle <= proposed_cycle
        && proposed_cycle <= support.valid_through_cycle
}

fn pair_observation_is_eligible(
    observation: SurvivalPairGoldObservation,
    installation_id: InstallationId,
    current_cycle: u64,
) -> bool {
    installation_id.is_known()
        && observation.pair_id != 0
        && observation.origin_installation_id == installation_id.0
        && observation.family == ActuatorFamily::InteractionQos
        && observation.action_class == ActionClass::InteractionForeground
        && observation.treatment_decision_id != DecisionId(0)
        && observation.effect_micros > 0
        && observation.effective
        && !observation.harmful
        && observation.observed_cycle != 0
        && observation.observed_cycle <= current_cycle
}

fn clean_authoritative_summary(summary: SurvivalRecoverySummary) -> bool {
    summary.authoritative
        && summary.closed_cleanly
        && summary.failures_delta == 0
        && summary.rollback_failures_delta == 0
        && summary.decision_event_drops_delta == 0
        && summary.protected_admissions_delta == 0
}

fn positive_gain_bps(before: u64, after: u64) -> Option<u16> {
    if before == 0 {
        return None;
    }
    let gain = before.saturating_sub(after);
    Some(((u128::from(gain) * 10_000) / u128::from(before)).min(u128::from(10_000_u16)) as u16)
}

fn signed_gain_bps(before: u64, after: u64) -> Option<i16> {
    if before == 0 {
        return None;
    }
    let magnitude = if after <= before {
        ((u128::from(before - after) * 10_000) / u128::from(before)) as i128
    } else {
        -(((u128::from(after - before) * 10_000) / u128::from(before)) as i128)
    };
    Some(magnitude.clamp(-10_000, 10_000) as i16)
}

fn survival_supported_action_classes(
    recurrence: &SurvivalEpisode,
    tag: &SurvivalSupportTag,
) -> Vec<SafeActionClass> {
    let mut classes = Vec::with_capacity(SIMULATION_HORIZON);
    for support in recurrence
        .decisions
        .iter()
        .filter(|decision| {
            decision.authority_eligible
                && matches!(
                    decision.disposition,
                    DecisionDisposition::Applied | DecisionDisposition::Reverted
                )
                && decision_belongs_to_closed_episode(recurrence, decision)
        })
        .filter_map(|decision| decision.survival_support.as_ref())
    {
        if support.strategy_id == tag.strategy_id
            && support.source_episode_id == tag.source_episode_id
            && support.recurrence_episode_id == tag.recurrence_episode_id
            && support.generation == tag.generation
            && support.daemon_epoch == tag.daemon_epoch
            && support.capability_revision == tag.capability_revision
            && support.session_revision == tag.session_revision
            && !classes.contains(&support.action_class)
        {
            classes.push(support.action_class);
        }
    }
    classes
}

fn episode_contains_cycle(episode: &SurvivalEpisode, observed_cycle: u64) -> bool {
    if observed_cycle == 0 || episode.capture_started_cycle > observed_cycle {
        return false;
    }
    let upper_bound = match episode.closure {
        None => episode.last_observed_cycle,
        Some(EpisodeClosure::Closed) => episode.closed_cycle.unwrap_or(0).saturating_add(1),
        Some(EpisodeClosure::Censored(_)) => episode.closed_cycle.unwrap_or(0),
    };
    upper_bound >= observed_cycle
}

fn push_bounded<T>(queue: &mut VecDeque<T>, value: T, maximum: usize) {
    if queue.len() == maximum {
        queue.pop_front();
    }
    queue.push_back(value);
}

fn push_bounded_vec<T>(values: &mut Vec<T>, value: T, maximum: usize) {
    if values.len() == maximum {
        values.remove(0);
    }
    values.push(value);
}

fn frame_for(
    world: &WorldStateSnapshot,
    capture_cycle: u64,
    monotonic_ms: u64,
    signals: &[IncidentSignal],
) -> SurvivalFrame {
    let incident_mask = signals
        .iter()
        .fold(0, |mask, signal| mask | signal.kind.bit());
    let peak_severity_q = signals
        .iter()
        .map(|signal| quantize(signal.severity))
        .max()
        .unwrap_or(0);
    SurvivalFrame {
        capture_cycle,
        monotonic_ms,
        incident_mask,
        peak_severity_q,
        workload_hash: world.identity.workload_id,
        feature_digest_q: feature_digest(world),
    }
}

fn feature_digest(world: &WorldStateSnapshot) -> u16 {
    let mut accumulator = 0_u64;
    for value in world.features.values().iter().take(32) {
        accumulator = accumulator
            .wrapping_mul(1_099_511_628_211)
            .wrapping_add(value.to_bits() as u64);
    }
    (accumulator % 10_001) as u16
}

fn quantize(value: f32) -> u16 {
    (value.clamp(0.0, 1.0) * 10_000.0).round() as u16
}

fn aggregate_kind(signals: &[IncidentSignal]) -> Option<IncidentKind> {
    let first = signals.first()?.kind;
    if signals.iter().skip(1).any(|signal| signal.kind != first) {
        Some(IncidentKind::Composite)
    } else {
        Some(first)
    }
}

fn merge_kind(left: IncidentKind, right: IncidentKind) -> IncidentKind {
    if left == right {
        left
    } else {
        IncidentKind::Composite
    }
}

fn fingerprint_match_q(current: IncidentFingerprint, stored: IncidentFingerprint) -> u16 {
    let kind_q = u16::from(current.kind == stored.kind) * 6_000;
    let workload_q = u16::from(current.workload_hash == stored.workload_hash) * 2_500;
    let feature_delta = current.feature_digest_q.abs_diff(stored.feature_digest_q);
    let feature_q = 1_500_u16.saturating_sub(feature_delta.min(1_500));
    kind_q.saturating_add(workload_q).saturating_add(feature_q)
}

fn step_order(left: &StrategyStep, right: &StrategyStep) -> Ordering {
    left.action_class
        .cmp(&right.action_class)
        .then(left.timing.cmp(&right.timing))
        .then(left.intensity_q.cmp(&right.intensity_q))
        .then(left.ttl_ms.cmp(&right.ttl_ms))
}

fn bounded_candidates(candidates: &[StrategyStep]) -> Vec<StrategyStep> {
    let mut bounded: Vec<_> = candidates
        .iter()
        .filter(|step| step_valid(step))
        .cloned()
        .collect();
    bounded.sort_by(step_order);
    bounded.dedup();
    bounded.truncate(MAX_CANDIDATES);
    bounded
}

/// Pure deterministic CPU oracle for an optional worker. It deliberately
/// receives and returns data only; strategy insertion happens exclusively in
/// `SurvivalEvolutionEngine::accept_simulation_result`.
pub fn simulate_request(request: &SurvivalSimulationRequest) -> SurvivalSimulationResult {
    simulate_request_guarded(request, &mut || true)
        .expect("unrestricted deterministic simulation cannot be cancelled")
}

fn simulate_request_guarded(
    request: &SurvivalSimulationRequest,
    still_authorized: &mut dyn FnMut() -> bool,
) -> Option<SurvivalSimulationResult> {
    if !still_authorized() {
        return None;
    }
    let candidates = bounded_candidates(&request.candidates);
    let eligible = request.episode.closure == Some(EpisodeClosure::Closed)
        && request.deadline_mono_ms >= request.captured_mono_ms;
    let model_advice = request_model_advice(request);
    let available_source_mask = model_advice.map_or(0, |advice| advice.available_source_mask);
    let steps = if eligible {
        let allowed = eligible_candidates(&candidates, model_advice, available_source_mask);
        deterministic_beam_search_guarded(
            &request.episode,
            &allowed,
            model_advice,
            available_source_mask,
            still_authorized,
        )?
    } else {
        Vec::new()
    };
    let evaluation = model_evaluation(&steps, model_advice, available_source_mask);
    if !still_authorized() {
        return None;
    }
    let decisive_source_mask = if eligible {
        decisive_source_mask(
            &request.episode,
            &candidates,
            model_advice,
            available_source_mask,
            &steps,
        )
    } else {
        0
    };
    if !still_authorized() {
        return None;
    }
    Some(SurvivalSimulationResult {
        completed_mono_ms: 0,
        identity: request.identity,
        generation: request.generation,
        episode_id: request.episode.id,
        captured_mono_ms: request.captured_mono_ms,
        deadline_mono_ms: request.deadline_mono_ms,
        advice_digest: request.advice_digest,
        available_source_mask,
        consumed_source_mask: evaluation.consumed_source_mask,
        decisive_source_mask,
        predicted_outcome_q: evaluated_sequence_score(
            &request.episode,
            &steps,
            model_advice,
            available_source_mask,
        ),
        uncertainty_q: uncertainty_for(&request.episode, &steps, evaluation),
        steps,
        bronze_advisory: true,
        explored_candidates: candidates.len(),
        beam_width: SIMULATION_BEAM_WIDTH,
        horizon: SIMULATION_HORIZON,
    })
}

fn deterministic_beam_search(
    episode: &SurvivalEpisode,
    candidates: &[StrategyStep],
    model_advice: Option<&SurvivalModelAdvice>,
    available_source_mask: u16,
) -> Vec<StrategyStep> {
    deterministic_beam_search_guarded(
        episode,
        candidates,
        model_advice,
        available_source_mask,
        &mut || true,
    )
    .expect("unrestricted search cannot be cancelled")
}

fn deterministic_beam_search_guarded(
    episode: &SurvivalEpisode,
    candidates: &[StrategyStep],
    model_advice: Option<&SurvivalModelAdvice>,
    available_source_mask: u16,
    still_authorized: &mut dyn FnMut() -> bool,
) -> Option<Vec<StrategyStep>> {
    let mut beam = vec![Vec::new()];
    for _ in 0..SIMULATION_HORIZON {
        if !still_authorized() {
            return None;
        }
        let mut expanded = Vec::with_capacity(beam.len().saturating_mul(candidates.len()));
        for sequence in &beam {
            if !still_authorized() {
                return None;
            }
            for candidate in candidates {
                let mut next = sequence.clone();
                next.push(candidate.clone());
                expanded.push(next);
            }
        }
        if !still_authorized() {
            return None;
        }
        expanded.sort_by(|left, right| {
            evaluated_sequence_score(episode, right, model_advice, available_source_mask)
                .cmp(&evaluated_sequence_score(
                    episode,
                    left,
                    model_advice,
                    available_source_mask,
                ))
                .then_with(|| sequence_order(left, right))
        });
        expanded.dedup();
        expanded.truncate(SIMULATION_BEAM_WIDTH);
        if expanded.is_empty() {
            break;
        }
        beam = expanded;
    }
    if !still_authorized() {
        return None;
    }
    Some(
        beam.into_iter()
            .max_by(|left, right| {
                evaluated_sequence_score(episode, left, model_advice, available_source_mask)
                    .cmp(&evaluated_sequence_score(
                        episode,
                        right,
                        model_advice,
                        available_source_mask,
                    ))
                    .then_with(|| sequence_order(right, left))
            })
            .unwrap_or_default(),
    )
}

fn sequence_score(episode: &SurvivalEpisode, steps: &[StrategyStep]) -> i16 {
    let severity = i32::from(episode.peak_severity_q) / 100;
    let benefit: i32 = steps
        .iter()
        .map(|step| match step.action_class {
            SafeActionClass::CancelOptionalCompute => 24,
            SafeActionClass::ReduceSpeculation => 21,
            SafeActionClass::TuneBudget => 18,
            SafeActionClass::InteractionQos => 16,
            SafeActionClass::InteractiveIoRelease => 15,
            SafeActionClass::TemporalBoost => 12,
        })
        .sum();
    let cost: i32 = steps
        .iter()
        .map(|step| i32::from(step.intensity_q) / 1_250 + (step.ttl_ms / 20_000) as i32)
        .sum();
    let diversity_bonus = steps
        .iter()
        .enumerate()
        .filter(|(index, step)| {
            steps[..*index]
                .iter()
                .all(|prior| prior.action_class != step.action_class)
        })
        .count() as i32
        * 3;
    (severity + benefit + diversity_bonus - cost).clamp(i16::MIN as i32, i16::MAX as i32) as i16
}

fn evaluated_sequence_score(
    episode: &SurvivalEpisode,
    steps: &[StrategyStep],
    model_advice: Option<&SurvivalModelAdvice>,
    available_source_mask: u16,
) -> i16 {
    let base = i32::from(sequence_score(episode, steps));
    let evaluation = model_evaluation(steps, model_advice, available_source_mask);
    (base + i32::from(evaluation.score_delta_q)).clamp(i16::MIN as i32, i16::MAX as i32) as i16
}

fn uncertainty_for(
    episode: &SurvivalEpisode,
    steps: &[StrategyStep],
    evaluation: ModelEvaluation,
) -> u16 {
    let closure_penalty = match episode.closure {
        Some(EpisodeClosure::Closed) => 0,
        Some(EpisodeClosure::Censored(_)) | None => 1_500,
    };
    let action_penalty = (steps.len() as u16).saturating_mul(350);
    3_000_u16
        .saturating_add(closure_penalty)
        .saturating_add(action_penalty)
        .saturating_add(evaluation.nars_uncertainty_penalty_q)
        .saturating_sub(evaluation.causal_uncertainty_reduction_q)
        .min(MODEL_QUANTUM_MAX)
}

#[derive(Debug, Clone, Copy, Default)]
struct ModelEvaluation {
    score_delta_q: i16,
    causal_uncertainty_reduction_q: u16,
    nars_uncertainty_penalty_q: u16,
    consumed_source_mask: u16,
}

fn request_model_advice(request: &SurvivalSimulationRequest) -> Option<&SurvivalModelAdvice> {
    let advice = request.model_advice.as_ref()?;
    // Advice belongs to its episode, and the episode is history. Requiring the
    // advice's identity to *equal* the request's meant it was checked against
    // the live world, which has advanced at least one revision by the time a
    // permit is granted - so every piece of attached advice was discarded on
    // arrival, `available_source_mask` collapsed to zero, and the simulation
    // ran as though no model had ever spoken. What has to hold is that no
    // authority boundary was crossed between the advice and the request.
    let valid = advice.identity.shares_authority_with(request.identity)
        && advice.generation == request.generation
        && advice.episode_id == request.episode.id
        && advice.digest() == request.advice_digest
        && advice.available_source_mask == request.available_source_mask
        && advice.serialized_len() <= MAX_SURVIVAL_MODEL_ADVICE_BYTES;
    valid.then_some(advice)
}

fn eligible_candidates(
    candidates: &[StrategyStep],
    model_advice: Option<&SurvivalModelAdvice>,
    available_source_mask: u16,
) -> Vec<StrategyStep> {
    candidates
        .iter()
        .filter(|step| !exact_world_vetoes(step, model_advice, available_source_mask))
        .cloned()
        .collect()
}

fn exact_world_vetoes(
    step: &StrategyStep,
    model_advice: Option<&SurvivalModelAdvice>,
    available_source_mask: u16,
) -> bool {
    let Some(advice) = model_advice else {
        return false;
    };
    if nars_drift_is_high(advice, available_source_mask) {
        return false;
    }
    let slot = advice.action(step.action_class);
    source_is_available(slot, SURVIVAL_MODEL_SOURCE_WORLD, available_source_mask)
        && slot.world_exact
        && slot.world_quality_q >= MODEL_WORLD_MATURE_QUALITY_Q
        && slot.world_veto
        && slot.world_utility_q <= 0
}

fn model_evaluation(
    steps: &[StrategyStep],
    model_advice: Option<&SurvivalModelAdvice>,
    available_source_mask: u16,
) -> ModelEvaluation {
    let Some(advice) = model_advice else {
        return ModelEvaluation::default();
    };
    let high_nars_drift = nars_drift_is_high(advice, available_source_mask);
    let mut world_delta = 0_i16;
    let mut mpc_delta = 0_i16;
    let mut gpu_delta = 0_i16;
    let mut markov_supported = false;
    let mut causal_reduction = 0_u16;
    for step in steps {
        let slot = advice.action(step.action_class);
        if source_is_available(slot, SURVIVAL_MODEL_SOURCE_WORLD, available_source_mask)
            && slot.world_exact
            && slot.world_quality_q >= MODEL_WORLD_MATURE_QUALITY_Q
        {
            let contribution = if slot.world_veto && high_nars_drift {
                -12
            } else {
                (slot.world_utility_q / 834).clamp(-12, 12)
            };
            world_delta = world_delta.saturating_add(contribution);
        }
        if source_is_available(slot, SURVIVAL_MODEL_SOURCE_MPC, available_source_mask) {
            mpc_delta = mpc_delta.saturating_add(i16::from(slot.mpc_compatibility_q) * 6);
        }
        if source_is_available(slot, SURVIVAL_MODEL_SOURCE_MARKOV, available_source_mask)
            && step.timing == StrategyTiming::Onset
            && matches!(
                step.original_family,
                Some(ActuatorFamily::InteractionQos | ActuatorFamily::IoShaping)
            )
            && slot.markov_transition_q > 0
        {
            markov_supported = true;
        }
        if source_is_available(slot, SURVIVAL_MODEL_SOURCE_GPU, available_source_mask) {
            gpu_delta = gpu_delta.saturating_add(i16::from(slot.gpu_tiebreak_q));
        }
        if source_is_available(slot, SURVIVAL_MODEL_SOURCE_CAUSAL, available_source_mask) {
            causal_reduction = causal_reduction
                .max(slot.causal_confidence_q.saturating_mul(400) / MODEL_QUANTUM_MAX);
        }
    }
    world_delta = world_delta.clamp(-12, 12);
    mpc_delta = mpc_delta.clamp(-6, 6);
    gpu_delta = gpu_delta.clamp(-1, 1);
    let markov_delta = if markov_supported { 3 } else { 0 };
    let nars_penalty = if available_source_mask & SURVIVAL_MODEL_SOURCE_NARS != 0
        && advice.global_nars_drift_q > 0
        && !steps.is_empty()
    {
        advice.global_nars_drift_q / 10
    } else {
        0
    };
    let mut consumed_source_mask = 0;
    if world_delta != 0 {
        consumed_source_mask |= SURVIVAL_MODEL_SOURCE_WORLD;
    }
    if mpc_delta != 0 {
        consumed_source_mask |= SURVIVAL_MODEL_SOURCE_MPC;
    }
    if markov_delta != 0 {
        consumed_source_mask |= SURVIVAL_MODEL_SOURCE_MARKOV;
    }
    if gpu_delta != 0 {
        consumed_source_mask |= SURVIVAL_MODEL_SOURCE_GPU;
    }
    if causal_reduction != 0 {
        consumed_source_mask |= SURVIVAL_MODEL_SOURCE_CAUSAL;
    }
    if nars_penalty != 0 {
        consumed_source_mask |= SURVIVAL_MODEL_SOURCE_NARS;
    }
    ModelEvaluation {
        score_delta_q: world_delta
            .saturating_add(mpc_delta)
            .saturating_add(markov_delta)
            .saturating_add(gpu_delta),
        causal_uncertainty_reduction_q: causal_reduction.min(400),
        nars_uncertainty_penalty_q: nars_penalty.min(1_000),
        consumed_source_mask,
    }
}

fn source_is_available(
    slot: &SurvivalModelActionAdvice,
    source: u16,
    available_source_mask: u16,
) -> bool {
    available_source_mask & source != 0 && slot.source_mask & source != 0
}

fn nars_drift_is_high(advice: &SurvivalModelAdvice, available_source_mask: u16) -> bool {
    available_source_mask & SURVIVAL_MODEL_SOURCE_NARS != 0
        && advice.global_nars_drift_q >= MODEL_NARS_HIGH_DRIFT_Q
}

fn decisive_source_mask(
    episode: &SurvivalEpisode,
    candidates: &[StrategyStep],
    model_advice: Option<&SurvivalModelAdvice>,
    available_source_mask: u16,
    winning_steps: &[StrategyStep],
) -> u16 {
    let mut decisive = 0;
    for source in [
        SURVIVAL_MODEL_SOURCE_WORLD,
        SURVIVAL_MODEL_SOURCE_CAUSAL,
        SURVIVAL_MODEL_SOURCE_GPU,
        SURVIVAL_MODEL_SOURCE_MPC,
        SURVIVAL_MODEL_SOURCE_MARKOV,
        SURVIVAL_MODEL_SOURCE_NARS,
    ] {
        if available_source_mask & source == 0 {
            continue;
        }
        let ablated_mask = available_source_mask & !source;
        let ablated_candidates = eligible_candidates(candidates, model_advice, ablated_mask);
        let ablated_winner =
            deterministic_beam_search(episode, &ablated_candidates, model_advice, ablated_mask);
        if ablated_winner != winning_steps {
            decisive |= source;
        }
    }
    decisive
}

fn sequence_order(left: &[StrategyStep], right: &[StrategyStep]) -> Ordering {
    left.iter()
        .zip(right)
        .map(|(left, right)| step_order(left, right))
        .find(|ordering| *ordering != Ordering::Equal)
        .unwrap_or_else(|| left.len().cmp(&right.len()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::installation_identity::InstallationId;
    use crate::engine::world_state::FeatureStore;

    fn snapshot(revision: u64) -> WorldStateSnapshot {
        WorldStateSnapshot::new(
            WorldIdentity {
                daemon_epoch: 7,
                revision,
                workload_id: 11,
                capability_revision: 3,
                thermal_revision: 5,
                process_revision: 13,
                session_revision: 17,
                kill_switch: false,
                sleeping: false,
            },
            revision,
            FeatureStore::try_new(1, vec![0.25]).unwrap(),
        )
        .unwrap()
    }

    #[test]
    fn associative_shadow_is_wired_without_mutating_survival_authority() {
        let mut engine = SurvivalEvolutionEngine::new();
        let before = engine.persisted_state();
        let sources = SurvivalSourceAvailability {
            memory: true,
            stutter: true,
            ..Default::default()
        };
        for n in 0..=6 {
            engine.observe_associative_shadow(&snapshot(n + 1), n * 5_000, sources, &[]);
        }
        assert_eq!(engine.status().associative_shadow.samples, 1);
        assert_eq!(engine.persisted_state(), before);
        assert_eq!(engine.status().prearm_intents_total, 0);
        let stale = IncidentSignal::new(IncidentKind::Memory, 0.9, 1.0, 1, 0).unwrap();
        engine.observe_associative_shadow(&snapshot(8), 35_000, sources, &[stale]);
        assert_eq!(
            engine.status().associative_shadow.blocker,
            "source-unavailable"
        );
        assert_eq!(engine.status().dropped_signals, 0);
    }

    fn closed_engine() -> (SurvivalEvolutionEngine, WorldStateSnapshot) {
        let world = snapshot(1);
        let mut engine = SurvivalEvolutionEngine::new();
        let signal = IncidentSignal::new(IncidentKind::Memory, 0.9, 1.0, 1, 0).unwrap();
        engine.observe(&world, 0, &[signal], 30.0);
        engine.observe(&world, 1, &[], 30.0);
        engine.observe(&world, RECOVERY_MS + 1, &[], 30.0);
        let episode_id = engine.episodes().back().unwrap().id;
        engine
            .simulate_closed_episode(
                world.identity,
                engine.generation(),
                episode_id,
                &[StrategyStep::new(
                    SafeActionClass::ReduceSpeculation,
                    StrategyTiming::Immediate,
                    4_000,
                    1_000,
                )],
            )
            .unwrap();
        (engine, world)
    }

    #[test]
    fn prearm_intent_binds_the_episode_created_at_recurrence_onset() {
        let (mut engine, world) = closed_engine();
        let source_episode_id = engine.strategies.back().unwrap().source_episode_ids[0];
        engine.readiness = SurvivalReadiness::Prearm;

        let observation = engine.observe(
            &world,
            RECOVERY_MS.saturating_add(2),
            &[IncidentSignal::new(
                IncidentKind::Memory,
                0.9,
                1.0,
                2,
                RECOVERY_MS.saturating_add(2),
            )
            .unwrap()],
            30.0,
        );

        let intent = observation.prearm_intent.expect("post-onset intent");
        assert_eq!(intent.source_episode_id, Some(source_episode_id));
        assert_eq!(
            intent.recurrence_episode_id,
            engine.active_episode().unwrap().id
        );
        assert_ne!(intent.recurrence_episode_id, source_episode_id);
        assert_eq!(
            intent.strategy_uncertainty_q,
            engine.strategies.back().unwrap().uncertainty_q
        );
    }

    #[test]
    fn persisted_context_keeps_authority_only_for_the_same_origin_capability_and_schema() {
        let (engine, _) = closed_engine();
        let state = engine.persisted_state_for(InstallationId(44), 3);
        assert_eq!(state.origin, InstallationId(44));
        assert_eq!(state.capability_revision, 3);
        assert_eq!(
            state.context_schema_version,
            SURVIVAL_CONTEXT_SCHEMA_VERSION
        );

        let same = SurvivalEvolutionEngine::from_persisted_for_context(
            state.clone(),
            InstallationId(44),
            3,
            SURVIVAL_CONTEXT_SCHEMA_VERSION,
        )
        .unwrap();
        assert_eq!(same.episodes().len(), 1);
        assert_eq!(same.strategies().len(), 1);

        let foreign = SurvivalEvolutionEngine::from_persisted_for_context(
            state,
            InstallationId(45),
            3,
            SURVIVAL_CONTEXT_SCHEMA_VERSION,
        )
        .unwrap();
        assert_eq!(foreign.episodes().len(), 1);
        assert!(foreign.strategies().is_empty());
    }

    #[test]
    fn current_schema_legacy_reverted_credits_are_demoted_on_same_origin_restore() {
        let (engine, _) = closed_engine();
        let mut state = engine.persisted_state_for(InstallationId(44), 3);
        let episode = state.episodes.first_mut().expect("closed episode");
        // Compatibility `observe()` uses monotonic time for cycles and this
        // fixture starts at zero. An issued DecisionId can only be projected
        // from a positive cycle within that still-closed incident.
        let start = episode.incident_started_cycle.max(1);
        let end = episode.last_observed_cycle;
        assert!(start <= end);
        episode.decisions.push(ProjectedDecision {
            decision_id: DecisionId(99_123),
            disposition: DecisionDisposition::Reverted,
            authority_eligible: true, // forged/stale legacy authority bit
            proposed_cycle: start,
            observed_cycle: end,
            observed_mono_ms: 0,
            survival_support: None,
        });
        // A same-schema, same-installation checkpoint previously preserved
        // this bare label as causal Survival support. Preserve the terminal
        // history but never reconstruct missing per-effect ACKs at restore.
        let restored = SurvivalEvolutionEngine::from_persisted_for_context(
            state,
            InstallationId(44),
            3,
            SURVIVAL_CONTEXT_SCHEMA_VERSION,
        )
        .unwrap();
        let restored_receipt = restored.episodes()[0]
            .decisions
            .iter()
            .find(|decision| decision.decision_id == DecisionId(99_123))
            .expect("historical negative disposition retained");
        assert_eq!(restored_receipt.disposition, DecisionDisposition::Reverted);
        assert!(!restored_receipt.authority_eligible);
    }

    #[test]
    fn legacy_persisted_json_defaults_to_descriptive_history_only() {
        let (engine, _) = closed_engine();
        let current = engine.persisted_state_for(InstallationId(44), 3);
        let mut legacy_json = serde_json::to_value(current).unwrap();
        let object = legacy_json.as_object_mut().unwrap();
        object.remove("origin");
        object.remove("capability_revision");
        object.remove("context_schema_version");
        let legacy: SurvivalEvolutionPersisted = serde_json::from_value(legacy_json).unwrap();
        assert_eq!(legacy.origin, InstallationId::UNKNOWN);
        assert_eq!(legacy.capability_revision, 0);
        assert_eq!(legacy.context_schema_version, 0);

        let restored = SurvivalEvolutionEngine::from_persisted_for_context(
            legacy,
            InstallationId(44),
            3,
            SURVIVAL_CONTEXT_SCHEMA_VERSION,
        )
        .unwrap();
        assert_eq!(restored.episodes().len(), 1);
        assert!(restored.strategies().is_empty());
    }

    #[test]
    fn compaction_evicts_oldest_episode_and_keeps_remaining_strategy_sources() {
        let (engine, _) = closed_engine();
        let mut state = engine.persisted_state();
        let oldest_episode = state.episodes[0].clone();
        let mut newest_episode = oldest_episode.clone();
        newest_episode.id = oldest_episode.id + 1;
        newest_episode.capture_started_cycle += 10_000;
        newest_episode.incident_started_cycle += 10_000;
        newest_episode.last_observed_cycle += 10_000;
        newest_episode.closed_cycle = newest_episode.closed_cycle.map(|cycle| cycle + 10_000);
        newest_episode.started_mono_ms += 10_000;
        newest_episode.closed_mono_ms = newest_episode.closed_mono_ms.map(|mono| mono + 10_000);

        let oldest_strategy = state.strategies[0].clone();
        let mut newest_strategy = oldest_strategy.clone();
        newest_strategy.id = oldest_strategy.id + 1;
        newest_strategy.source_episode_ids = vec![newest_episode.id];
        let mut spanning_strategy = newest_strategy.clone();
        spanning_strategy.id = newest_strategy.id + 1;
        spanning_strategy.source_episode_ids = vec![oldest_episode.id, newest_episode.id];
        let mut compacted_spanning_strategy = spanning_strategy.clone();
        compacted_spanning_strategy.source_episode_ids = vec![newest_episode.id];

        state.episodes = vec![oldest_episode, newest_episode.clone()];
        state.strategies = vec![oldest_strategy, newest_strategy.clone(), spanning_strategy];

        let expected = SurvivalEvolutionPersisted {
            episodes: vec![newest_episode],
            strategies: vec![newest_strategy, compacted_spanning_strategy],
            ..state.clone()
        };
        let limit = serde_json::to_vec_pretty(&expected).unwrap().len();
        let compacted = compact_persisted_state_to_limit(state, limit).expect("compactable");

        assert_eq!(compacted.episodes.len(), 1);
        assert_eq!(compacted.episodes[0].id, 2);
        assert_eq!(compacted.strategies.len(), 2);
        assert_eq!(compacted.strategies[0].source_episode_ids, vec![2]);
        assert_eq!(compacted.strategies[1].source_episode_ids, vec![2]);
    }

    fn local_lab_candidate(
        treatment_provenance: crate::engine::telemetry_medallion::EvidenceProvenance,
    ) -> Option<crate::engine::evidence::EvidenceCandidate> {
        use crate::engine::decision_ledger::{
            ActuatorDecisionEvent, ActuatorDecisionOutcome, CycleDecisionEvents, DecisionLedger,
            MeasurementWindow, ObservedOutcome, TelemetryOutcomeSample,
        };
        use crate::engine::exploration_scheduler::{
            ActionClass, ExplorationArm, ExplorationContext, ExplorationOrigin, HardwareIdentity,
        };
        use crate::engine::microexperiment_lab::{
            ArmKind, ExecutionClosure, HorizonClosure, MicroexperimentLab, PairCandidate,
            PairEndpoint, PairGates, PairProgress, RollbackClosure,
        };
        use crate::engine::telemetry_medallion::{
            EvidenceProvenance, EvidenceTier, TelemetryContextSummary,
        };

        let origin = ExplorationOrigin {
            installation_id: 0xA110,
            hardware: HardwareIdentity {
                p_core_count: 4,
                e_core_count: 6,
                ram_gib: 16,
            },
        };
        let candidate = PairCandidate {
            sequence: 1,
            origin,
            family: ActuatorFamily::InteractionQos,
            action_class: ActionClass::InteractionForeground,
            treatment_arm: ExplorationArm::InteractionQosStandard,
            context: ExplorationContext::Interactive,
            action_key: "interaction_qos:foreground@standard".to_string(),
            stratum_hash: 0x51,
            horizon_cycles: 12,
            washout_cycles: 3,
            minimum_effect_micros: 500,
        };
        let mut ledger = DecisionLedger::new();
        let mut events = CycleDecisionEvents::default();
        events.push(ActuatorDecisionEvent::local(
            "freeze:background",
            "Slack:pid:412",
            10,
            ActuatorDecisionOutcome::Applied,
            "actuation-broker",
            "sigstop returned 0",
        ));
        let control_id = ledger.ingest_cycle_events(&mut events).remove(0).id;
        let mut events = CycleDecisionEvents::default();
        events.push(ActuatorDecisionEvent::local(
            "freeze:background",
            "Slack:pid:412",
            20,
            ActuatorDecisionOutcome::Applied,
            "actuation-broker",
            "sigstop returned 0",
        ));
        let treatment_id = ledger.ingest_cycle_events(&mut events).remove(0).id;
        let mut lab = MicroexperimentLab::cold_start(origin);
        let assignment = lab
            .propose(candidate.clone(), PairGates::healthy_enabled())
            .expect("pair admitted");
        let endpoint = |arm: ArmKind, decision_id: u64, utility: i64| PairEndpoint {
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
        };
        let first = match assignment.first {
            ArmKind::Control => endpoint(ArmKind::Control, control_id.0, 1_000),
            ArmKind::Treatment => endpoint(ArmKind::Treatment, treatment_id.0, 2_000),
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
            ArmKind::Control => endpoint(ArmKind::Control, control_id.0, 1_000),
            ArmKind::Treatment => endpoint(ArmKind::Treatment, treatment_id.0, 2_000),
        };
        assert_eq!(
            lab.record_endpoint(assignment.id, second).unwrap(),
            PairProgress::ReadyToClose
        );
        lab.close_pair(assignment.id).expect("gold closed");
        let context = |cycle: u64, memory_pressure: f64| TelemetryContextSummary {
            cycle,
            timestamp_unix: 1_760_000_000 + cycle as i64,
            workload: "idle".to_string(),
            memory_pressure,
            fluidity_score: 1.0,
            ..TelemetryContextSummary::default()
        };
        let measured = |action_id,
                        decision_id,
                        pre: &TelemetryContextSummary,
                        post: &TelemetryContextSummary,
                        provenance,
                        proposed_tier| {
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
        };
        let control_pre = context(10, 0.62);
        let control_post = context(13, 0.55);
        let treatment_pre = context(20, 0.62);
        let treatment_post = context(23, 0.41);
        assert!(ledger.attach_observed_outcome(measured(
            7,
            control_id,
            &control_pre,
            &control_post,
            EvidenceProvenance::ObservedLocal,
            EvidenceTier::Gold,
        )));
        assert!(ledger.attach_observed_outcome(measured(
            8,
            treatment_id,
            &treatment_pre,
            &treatment_post,
            treatment_provenance,
            EvidenceTier::Gold,
        )));
        ledger.attribute_attached_outcomes();
        lab.consider_attributed_pairs(&ledger);
        lab.drain_evidence_candidates().pop()
    }

    fn attach_matching_scar(
        engine: &mut SurvivalEvolutionEngine,
        candidate: &crate::engine::evidence::EvidenceCandidate,
    ) {
        let strategy = engine
            .strategies
            .back_mut()
            .expect("closed engine has a strategy");
        let strategy_id = strategy.id;
        let source_episode_id = strategy.source_episode_ids[0];
        strategy.component_evidence.push(SurvivalComponentEvidence {
            strategy_id,
            action_class: SafeActionClass::InteractionQos,
            pair_id: candidate.experiment_id(),
            replication_fingerprint: candidate.replication_fingerprint().unwrap_or(0),
            treatment_decision_id: DecisionId(1),
            source_episode_id,
            recurrence_episode_id: source_episode_id,
            effect_micros: 1_000,
            recovery_time_gain_bps: 1_000,
            severity_auc_gain_bps: 1_000,
            peak_gain_bps: 0,
            validated_cycle: 1,
        });
    }

    fn attach_independent_replication(
        engine: &mut SurvivalEvolutionEngine,
        candidate: &crate::engine::evidence::EvidenceCandidate,
    ) {
        let strategy = engine
            .strategies
            .back_mut()
            .expect("closed engine has a strategy");
        let strategy_id = strategy.id;
        let source_episode_id = strategy.source_episode_ids[0];
        strategy.component_evidence.push(SurvivalComponentEvidence {
            strategy_id,
            action_class: SafeActionClass::InteractionQos,
            pair_id: candidate.experiment_id().saturating_add(1),
            replication_fingerprint: candidate.replication_fingerprint().unwrap_or(0),
            treatment_decision_id: DecisionId(2),
            source_episode_id,
            recurrence_episode_id: source_episode_id,
            effect_micros: 1_000,
            recovery_time_gain_bps: 1_000,
            severity_auc_gain_bps: 1_000,
            peak_gain_bps: 0,
            validated_cycle: 2,
        });
    }

    /// Test C. Survival can produce Promote.
    #[test]
    fn survival_can_produce_promote() {
        let candidate = local_lab_candidate(
            crate::engine::telemetry_medallion::EvidenceProvenance::ObservedLocal,
        )
        .expect("a local comparison is a candidate");
        assert!(
            !candidate.is_trusted(),
            "the Lab candidate is still not knowledge"
        );
        let (mut engine, world) = closed_engine();
        attach_matching_scar(&mut engine, &candidate);
        attach_independent_replication(&mut engine, &candidate);
        assert!(
            engine.enqueue_evidence_candidate(candidate.clone(), world.identity, 4),
            "a structurally valid local candidate enters Survival"
        );
        let decisions = engine.evaluate_pending_evidence(&world);
        assert_eq!(decisions.len(), 1, "Survival can produce Promote");
        let verdict = &decisions[0].verdict;
        assert_eq!(verdict.evidence_id, candidate.evidence_id());
        assert_eq!(verdict.verdict, SurvivalEvidenceVerdictKind::Promote);
        assert!(verdict.survives_context_change);
        assert!(verdict.repeated_success);
        assert!(!verdict.regression_detected);
        assert_eq!(engine.pending_evidence_len(), 0);
        assert!(
            local_lab_candidate(
                crate::engine::telemetry_medallion::EvidenceProvenance::SyntheticCounter,
            )
            .is_none(),
            "Unknown / non-local treatment must not Promote"
        );
    }

    /// Test L. Restarting Apollo does not delete valid pending evidence.
    #[test]
    fn restarting_apollo_does_not_delete_valid_pending_evidence() {
        let candidate = local_lab_candidate(
            crate::engine::telemetry_medallion::EvidenceProvenance::ObservedLocal,
        )
        .expect("a local comparison is a candidate");
        let (mut engine, world) = closed_engine();
        assert!(engine.enqueue_evidence_candidate(candidate.clone(), world.identity, 4));
        assert!(
            engine.evaluate_pending_evidence(&world).is_empty(),
            "Hold stays queued until a scar can corroborate the candidate"
        );
        assert_eq!(engine.pending_evidence_len(), 1);

        let state = engine.persisted_state_for(InstallationId(44), 3);
        assert_eq!(
            state.pending_evidence.len(),
            1,
            "Restarting Apollo does not delete valid pending evidence"
        );
        let encoded = serde_json::to_vec_pretty(&state).expect("pending evidence is persistable");
        let restored_state = sanitize_persisted_json(&encoded).expect("checkpoint reloads");
        let mut restored = SurvivalEvolutionEngine::from_persisted_for_context(
            restored_state,
            InstallationId(44),
            3,
            SURVIVAL_CONTEXT_SCHEMA_VERSION,
        )
        .expect("same origin and capability restore the queue");
        assert_eq!(
            restored.pending_evidence_len(),
            1,
            "Restarting Apollo does not delete valid pending evidence"
        );

        attach_matching_scar(&mut restored, &candidate);
        attach_independent_replication(&mut restored, &candidate);
        let decisions = restored.evaluate_pending_evidence(&world);
        assert_eq!(decisions.len(), 1);
        assert_eq!(
            decisions[0].verdict.verdict,
            SurvivalEvidenceVerdictKind::Promote
        );
        assert!(
            decisions[0].verdict.survives_restart,
            "restored flag → survives_restart"
        );
    }

    #[test]
    fn a_context_change_rejects_pending_evidence_instead_of_promoting() {
        let candidate = local_lab_candidate(
            crate::engine::telemetry_medallion::EvidenceProvenance::ObservedLocal,
        )
        .expect("a local comparison is a candidate");
        let (mut engine, world) = closed_engine();
        attach_matching_scar(&mut engine, &candidate);
        assert!(engine.enqueue_evidence_candidate(candidate, world.identity, 4));
        let mut foreign = world.clone();
        foreign.identity.workload_id = world.identity.workload_id + 1;
        let decisions = engine.evaluate_pending_evidence(&foreign);
        assert_eq!(decisions.len(), 1);
        assert_eq!(
            decisions[0].verdict.verdict,
            SurvivalEvidenceVerdictKind::Reject
        );
        assert!(!decisions[0].verdict.survives_context_change);
        assert_eq!(engine.pending_evidence_len(), 0);
    }
}

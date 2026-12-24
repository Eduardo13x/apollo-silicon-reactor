//! Central continuity authority for optional work and host mutations.
//!
//! The guardian is deliberately model-agnostic. It consumes already measured
//! state, derives bounded budgets from the capability graph, and mints the
//! permits required by mutation boundaries. Learned systems may propose work,
//! but they cannot manufacture continuity authority.

use std::collections::{BTreeSet, VecDeque};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::action_types::RootAction;
use super::capability_graph::{CapabilityGraph, CapabilityId};
use super::causal_saga::{hmac, Digest};
use super::memory_regime::MemoryRegimeEvidence;

const RECOVERY_HOLD_MS: u64 = 30_000;
const QUIESCENCE_HOLD_MS: u64 = 30_000;
const PERMIT_TTL_MS: u64 = 2_000;
const DISRUPTIVE_SETTLE_MS: u64 = 30_000;
const PURGE_COOLDOWN_MS: u64 = 10 * 60 * 1_000;
const PURGE_CIRCUIT_OPEN_MS: u64 = 30 * 60 * 1_000;
const CRITICAL_RAW_PRESSURE: f64 = 0.82;
const CRITICAL_P_OOM_30S: f64 = 0.80;
const SHADOW_HEALTHY_CYCLES: u64 = 500;
const SHADOW_MIN_MS: u64 = 15 * 60 * 1_000;
const CANARY_CASES: u64 = 500;
const MAX_OPTIONAL_RSS_BYTES: u64 = 64 * 1024 * 1024;
const MIN_OPTIONAL_RSS_BYTES: u64 = 16 * 1024 * 1024;
const BASELINE_SAMPLES: usize = 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ContinuityState {
    Quiescent,
    Nominal,
    Protected,
    Emergency,
    Recovery,
}

impl ContinuityState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Quiescent => "quiescent",
            Self::Nominal => "nominal",
            Self::Protected => "protected",
            Self::Emergency => "emergency",
            Self::Recovery => "recovery",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ContinuityRolloutPhase {
    Shadow,
    Canary,
    Active,
}

impl ContinuityRolloutPhase {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Shadow => "shadow",
            Self::Canary => "canary",
            Self::Active => "active",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ActionRisk {
    Restorative,
    SoftReversible,
    Disruptive,
    GlobalDisruptive,
}

impl ActionRisk {
    pub fn for_root_action(action: &RootAction) -> Self {
        match action {
            RootAction::UnfreezeProcess { .. }
            | RootAction::ToggleSpotlight { enabled: true, .. }
            | RootAction::QuarantineDaemon { active: false, .. } => Self::Restorative,
            RootAction::BoostProcess { .. } | RootAction::SetThreadQoS { .. } => {
                Self::SoftReversible
            }
            RootAction::ThrottleProcess { .. }
            | RootAction::FreezeProcess { .. }
            | RootAction::SetSysctl(_)
            | RootAction::SetMemorystatus { .. }
            | RootAction::ToggleSpotlight { enabled: false, .. }
            | RootAction::QuarantineDaemon { active: true, .. } => Self::Disruptive,
        }
    }

    fn for_purpose(action: &RootAction, purpose: AuthorityPurpose) -> Self {
        if purpose == AuthorityPurpose::Restore
            && matches!(
                action,
                RootAction::SetSysctl(_)
                    | RootAction::SetMemorystatus { .. }
                    | RootAction::SetThreadQoS { .. }
                    | RootAction::ToggleSpotlight { enabled: true, .. }
                    | RootAction::QuarantineDaemon { active: false, .. }
            )
        {
            return Self::Restorative;
        }
        Self::for_root_action(action)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthorityPurpose {
    Normal,
    Restore,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ContinuityIdentity {
    pub cycle: u64,
    pub daemon_epoch: u64,
    pub capability_revision: u64,
    pub monotonic_ms: u64,
}

/// What [`ContinuityInput::media_active`] is allowed to be built from.
///
/// The four arguments are not interchangeable, and treating them as one OR is
/// what put this host into `Protected` for 98 consecutive cycles on
/// 2026-09-09 while `coreaudiod` sat at 0.0% CPU:
///
/// * `call_in_progress` — a conferencing app owns a sleep assertion.
/// * `audio_session_active` — a direct audio-session reading says output is
///   live. A root LaunchDaemon rarely gets one (the HAL selectors are
///   per-login-session), so this is usually false here.
/// * `output_device_running` — `kAudioDevicePropertyDeviceIsRunningSomewhere`
///   as seen by the user-session context agent. This one is an **open
///   handle**, not playback: a tab holding an idle `AudioContext`, a paused
///   video whose pipeline is still up, and a chat app at rest all set it.
/// * `playback_moving` — `coreaudio_active::coreaudiod_is_moving_audio`.
///   coreaudiod is event-driven and only burns CPU while samples move
///   (measured on this host: 2.5-3.3% playing, exactly 0.00% idle).
///
/// So the first, second and fourth are positive evidence and each stands
/// alone. The third does not: on its own it means a process could play audio,
/// which is not a reason to stop thinking. `Protected` clears
/// `speculation_allowed`, and that closes the Markov prewarm gate — the one
/// path that could ever have tested the prediction Apollo was making about
/// the same browser that was holding the device open.
///
/// The narrowing is safe in the direction that matters: leaving `Protected`
/// still costs 30 s of continuous quiet ([`RECOVERY_HOLD_MS`]), while entering
/// it is immediate, so a dropped sample cannot unprotect a live session. The
/// broad device signal also stays in force in `adaptive_overhead`, which is
/// what guards realtime media flow; this predicate only governs whether
/// continuity parks disruptive actions and speculation.
pub const fn media_active_from_signals(
    call_in_progress: bool,
    audio_session_active: bool,
    _output_device_running: bool,
    playback_moving: bool,
) -> bool {
    call_in_progress || audio_session_active || playback_moving
}

/// GPU load is a fraction. Load alone does not identify an interactive game.
pub fn interactive_gpu_workload(
    load_fraction: f64,
    interaction_q: f64,
    media_active: bool,
) -> bool {
    (0.35..=1.0).contains(&load_fraction) && interaction_q >= 0.10 && !media_active
}

#[derive(Debug, Clone, Copy)]
pub struct ContinuityInput {
    pub identity: ContinuityIdentity,
    pub pressure_fresh: bool,
    pub thermal_fresh: bool,
    pub context_fresh: bool,
    pub media_active: bool,
    pub game_active: bool,
    pub visual_contention: bool,
    pub interactive_build: bool,
    pub stutter_risk: bool,
    pub fluidity_degraded: bool,
    pub useful_proposals: bool,
    pub pending_rollback: bool,
    pub incident_active: bool,
    /// Actual sleep/wake lifecycle transition. This enters Recovery.
    pub system_wake: bool,
    /// Ordinary event-mesh wake (interaction, WebFlow, pressure, lease, CLI).
    /// This wakes a quiescent brain without imposing the post-sleep hold.
    pub wake_event: bool,
    pub p95_cycle_ms: f64,
    pub idle_cpu_percent: f64,
    pub failures_total: u64,
    pub rollback_failures_total: u64,
    /// True only for a fresh measurement. An unwritten zero is not audio health.
    pub media_underruns_fresh: bool,
    pub media_underruns_total: u64,
    /// Positive device deadline overrun, not an underrun count or a health sample.
    pub audio_output_overload: bool,
}

impl Default for ContinuityInput {
    fn default() -> Self {
        Self {
            identity: ContinuityIdentity::default(),
            pressure_fresh: false,
            thermal_fresh: false,
            context_fresh: false,
            media_active: false,
            game_active: false,
            visual_contention: false,
            interactive_build: false,
            stutter_risk: false,
            fluidity_degraded: false,
            useful_proposals: false,
            pending_rollback: false,
            incident_active: false,
            system_wake: false,
            wake_event: false,
            p95_cycle_ms: 0.0,
            idle_cpu_percent: 0.0,
            failures_total: 0,
            rollback_failures_total: 0,
            media_underruns_fresh: false,
            media_underruns_total: 0,
            audio_output_overload: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContinuityBudget {
    pub state: ContinuityState,
    pub reason: String,
    pub rollout_phase: ContinuityRolloutPhase,
    pub adaptive_budget_enforced: bool,
    pub reason_budget_ms: u64,
    pub max_workers: usize,
    pub optional_rss_bytes: u64,
    pub persistence_allowed: bool,
    pub speculation_allowed: bool,
    pub deep_models_parked: bool,
    pub max_soft_actions: u8,
    pub fallback_poll: Duration,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContinuityBlocker {
    IdentityMismatch,
    PermitExpired,
    ProtectedState,
    SoftActionBudget,
    TargetAlreadyModified,
    DisruptiveSettling,
    PurgeEvidenceIncomplete,
    PurgeCooldown,
    PurgeCircuitOpen,
    PurgeAlreadyAuthorized,
}

impl ContinuityBlocker {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::IdentityMismatch => "identity-mismatch",
            Self::PermitExpired => "permit-expired",
            Self::ProtectedState => "protected-state",
            Self::SoftActionBudget => "soft-action-budget",
            Self::TargetAlreadyModified => "target-already-modified",
            Self::DisruptiveSettling => "disruptive-settling",
            Self::PurgeEvidenceIncomplete => "purge-evidence-incomplete",
            Self::PurgeCooldown => "purge-cooldown",
            Self::PurgeCircuitOpen => "purge-circuit-open",
            Self::PurgeAlreadyAuthorized => "purge-already-authorized",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContinuityPermit {
    identity: ContinuityIdentity,
    risk: ActionRisk,
    target_key: u64,
    action_key: u64,
    expires_at_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DirectActionTarget {
    pub pid: u32,
    pub start_sec: u64,
    pub start_usec: u64,
}

impl ContinuityPermit {
    pub fn durable_evidence(&self, action: &RootAction, purpose: AuthorityPurpose) -> Vec<u8> {
        let mut bytes = b"apollo/guardian-mechanical/v1\0".to_vec();
        for value in [
            self.identity.cycle,
            self.identity.daemon_epoch,
            self.identity.capability_revision,
            self.identity.monotonic_ms,
            self.target_key,
            self.action_key,
            self.expires_at_ms,
        ] {
            bytes.extend_from_slice(&value.to_be_bytes());
        }
        bytes.push(self.risk as u8);
        bytes.push(purpose as u8);
        bytes.extend_from_slice(&action.canonical_bytes());
        bytes
    }

    /// Authenticated form consumed by the durable restore capability. The
    /// MAC makes a copied action suffix insufficient to forge a live guardian
    /// decision at the restore boundary.
    pub fn durable_evidence_authenticated(
        &self,
        action: &RootAction,
        purpose: AuthorityPurpose,
        key: &Digest,
    ) -> Vec<u8> {
        let mut bytes = self.durable_evidence(action, purpose);
        let tag = hmac(key, &bytes);
        bytes.extend_from_slice(&tag);
        bytes
    }

    pub const fn issued_at_ms(&self) -> u64 {
        self.identity.monotonic_ms
    }
    pub const fn risk(&self) -> ActionRisk {
        self.risk
    }

    pub fn validates(
        &self,
        identity: ContinuityIdentity,
        action: &RootAction,
        now_ms: u64,
    ) -> bool {
        self.identity.cycle == identity.cycle
            && self.identity.daemon_epoch == identity.daemon_epoch
            && self.identity.capability_revision == identity.capability_revision
            && now_ms <= self.expires_at_ms
            && self.action_key == action_fingerprint(action)
            && self.target_key == action_target_key(action)
    }
}

#[derive(Debug, Clone)]
pub struct EmergencyEvidence {
    pub pressure_sample_fresh: bool,
    pub raw_pressure: f64,
    pub kernel_critical: bool,
    pub memory_regime: MemoryRegimeEvidence,
    pub p_oom_30s: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PurgeAuthorityKind {
    Manual,
    Emergency,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PurgeAuthority {
    identity: ContinuityIdentity,
    kind: PurgeAuthorityKind,
    nonce: u64,
    expires_at_ms: u64,
}

impl PurgeAuthority {
    pub const fn is_automatic(self) -> bool {
        matches!(self.kind, PurgeAuthorityKind::Emergency)
    }

    pub const fn nonce(self) -> u64 {
        self.nonce
    }

    pub fn validates(self, identity: ContinuityIdentity, now_ms: u64) -> bool {
        self.identity.cycle == identity.cycle
            && self.identity.daemon_epoch == identity.daemon_epoch
            && self.identity.capability_revision == identity.capability_revision
            && now_ms <= self.expires_at_ms
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ContinuityOutcomeSample {
    pub pressure: f64,
    pub swap_bytes: u64,
    pub p95_ms: f64,
    pub jitter_ms: f64,
    pub refaults_per_sec: f64,
    pub media_underruns: u64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ContinuityOutcome {
    pub before: ContinuityOutcomeSample,
    pub after: ContinuityOutcomeSample,
    pub harmful: bool,
    pub horizon_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PurgeCircuitState {
    Closed,
    Open { until_ms: u64 },
    HalfOpen,
}

#[derive(Debug, Clone, Copy)]
struct PendingPurgeOutcome {
    started_ms: u64,
    before: ContinuityOutcomeSample,
    samples_emitted: u8,
}

#[derive(Debug, Clone, Default)]
pub struct ContinuityCounters {
    pub blocked_actions: u64,
    pub stacked_actions_prevented: u64,
    pub purge_blocked: u64,
    pub purge_improvements: u64,
    pub purge_regressions: u64,
    pub quiescent_entries: u64,
}

pub struct ContinuityGuardian {
    identity: ContinuityIdentity,
    state: ContinuityState,
    reason: String,
    stable_since_ms: Option<u64>,
    quiet_since_ms: Option<u64>,
    rollout_phase: ContinuityRolloutPhase,
    rollout_started_ms: Option<u64>,
    healthy_cycles: u64,
    canary_cases: u64,
    last_failures_total: u64,
    last_rollback_failures_total: u64,
    last_media_underruns_total: Option<u64>,
    rollout_last_cycle: Option<(u64, u64, u64)>,
    rollout_blocker: &'static str,
    p95_baseline_samples: VecDeque<f64>,
    p95_baseline_ms: Option<f64>,
    modified_targets: BTreeSet<u64>,
    soft_actions_this_cycle: u8,
    disruptive_in_flight_until_ms: Option<u64>,
    purge_authorized_cycle: Option<u64>,
    next_purge_nonce: u64,
    last_purge_at_ms: Option<u64>,
    purge_circuit_open_until_ms: Option<u64>,
    pending_purge_outcome: Option<PendingPurgeOutcome>,
    last_outcome: Option<ContinuityOutcome>,
    counters: ContinuityCounters,
}

impl ContinuityGuardian {
    pub fn new(identity: ContinuityIdentity) -> Self {
        Self {
            identity,
            state: ContinuityState::Recovery,
            reason: "startup-recovery".to_string(),
            stable_since_ms: Some(identity.monotonic_ms),
            quiet_since_ms: None,
            rollout_phase: ContinuityRolloutPhase::Shadow,
            rollout_started_ms: None,
            healthy_cycles: 0,
            canary_cases: 0,
            last_failures_total: 0,
            last_rollback_failures_total: 0,
            last_media_underruns_total: None,
            rollout_last_cycle: None,
            rollout_blocker: "warmup",
            p95_baseline_samples: VecDeque::with_capacity(BASELINE_SAMPLES),
            p95_baseline_ms: None,
            modified_targets: BTreeSet::new(),
            soft_actions_this_cycle: 0,
            disruptive_in_flight_until_ms: None,
            purge_authorized_cycle: None,
            next_purge_nonce: 1,
            last_purge_at_ms: None,
            purge_circuit_open_until_ms: None,
            pending_purge_outcome: None,
            last_outcome: None,
            counters: ContinuityCounters::default(),
        }
    }

    pub const fn state(&self) -> ContinuityState {
        self.state
    }

    pub const fn rollout_phase(&self) -> ContinuityRolloutPhase {
        self.rollout_phase
    }

    pub const fn rollout_blocker(&self) -> &'static str {
        self.rollout_blocker
    }

    pub const fn counters(&self) -> &ContinuityCounters {
        &self.counters
    }

    pub const fn last_outcome(&self) -> Option<ContinuityOutcome> {
        self.last_outcome
    }

    pub fn note_wake(&mut self, identity: ContinuityIdentity) {
        self.identity = identity;
        self.state = ContinuityState::Recovery;
        self.reason = "wake-recovery".to_string();
        self.stable_since_ms = Some(identity.monotonic_ms);
        self.quiet_since_ms = None;
        self.reset_rollout_evidence(identity.monotonic_ms);
        self.reset_cycle_admission();
    }

    pub fn observe_preflight(
        &mut self,
        graph: &CapabilityGraph,
        input: ContinuityInput,
    ) -> ContinuityBudget {
        let scope_changed = input.identity.daemon_epoch != self.identity.daemon_epoch
            || input.identity.capability_revision != self.identity.capability_revision;
        if scope_changed {
            self.reset_rollout_evidence(input.identity.monotonic_ms);
        }
        if input.system_wake {
            self.note_wake(input.identity);
        }
        if input.identity.cycle != self.identity.cycle || scope_changed {
            self.identity = input.identity;
            self.reset_cycle_admission();
        }

        let protection_reason = protection_reason(graph, input);
        if let Some(reason) = protection_reason {
            self.state = ContinuityState::Protected;
            self.reason = reason.to_string();
            self.stable_since_ms = None;
            self.quiet_since_ms = None;
        } else {
            self.advance_stable_state(input);
        }

        self.advance_rollout(input);
        self.budget(graph, input.identity.cycle)
    }

    fn advance_stable_state(&mut self, input: ContinuityInput) {
        let now_ms = input.identity.monotonic_ms;
        if matches!(
            self.state,
            ContinuityState::Recovery | ContinuityState::Protected | ContinuityState::Emergency
        ) {
            let stable_since = *self.stable_since_ms.get_or_insert(now_ms);
            if now_ms.saturating_sub(stable_since) >= RECOVERY_HOLD_MS {
                self.state = ContinuityState::Nominal;
                self.reason = "stable".to_string();
                self.quiet_since_ms = Some(now_ms);
            }
            return;
        }

        if input.wake_event
            || input.useful_proposals
            || input.pending_rollback
            || input.incident_active
        {
            self.state = ContinuityState::Nominal;
            self.reason = if input.wake_event {
                "event-wake"
            } else {
                "useful-work"
            }
            .to_string();
            self.quiet_since_ms = None;
            return;
        }

        let quiet_since = *self.quiet_since_ms.get_or_insert(now_ms);
        if now_ms.saturating_sub(quiet_since) >= QUIESCENCE_HOLD_MS {
            if self.state != ContinuityState::Quiescent {
                self.counters.quiescent_entries = self.counters.quiescent_entries.saturating_add(1);
            }
            self.state = ContinuityState::Quiescent;
            self.reason = "no-useful-work".to_string();
        }
    }

    fn advance_rollout(&mut self, input: ContinuityInput) {
        let cycle_key = (
            input.identity.daemon_epoch,
            input.identity.capability_revision,
            input.identity.cycle,
        );
        let already_counted = self.rollout_last_cycle.is_some_and(|previous| {
            previous.0 == cycle_key.0 && previous.1 == cycle_key.1 && previous.2 >= cycle_key.2
        });
        if !already_counted {
            self.rollout_last_cycle = Some(cycle_key);
        }
        let p95_regression_ok = self
            .p95_baseline_ms
            .is_none_or(|baseline| input.p95_cycle_ms <= baseline * 1.10);
        let audio_unknown = input.media_active && !input.media_underruns_fresh;
        let audio_unchanged = !input.media_underruns_fresh
            || self
                .last_media_underruns_total
                .is_none_or(|previous| input.media_underruns_total == previous);
        let healthy = input.p95_cycle_ms.is_finite()
            && input.p95_cycle_ms < 75.0
            && p95_regression_ok
            && input.idle_cpu_percent.is_finite()
            && input.idle_cpu_percent < 1.0
            && !input.stutter_risk
            && !input.fluidity_degraded
            && input.failures_total == self.last_failures_total
            && input.rollback_failures_total == self.last_rollback_failures_total
            && !audio_unknown
            && !input.audio_output_overload
            && audio_unchanged;
        self.last_failures_total = input.failures_total;
        self.last_rollback_failures_total = input.rollback_failures_total;
        if input.media_underruns_fresh {
            self.last_media_underruns_total = Some(input.media_underruns_total);
        }

        if !healthy {
            self.rollout_phase = ContinuityRolloutPhase::Shadow;
            self.healthy_cycles = 0;
            self.canary_cases = 0;
            self.rollout_started_ms = Some(input.identity.monotonic_ms);
            self.rollout_blocker = if input.audio_output_overload {
                "audio-output-overload"
            } else if audio_unknown {
                "audio-health-unavailable"
            } else {
                "health-regression"
            };
            return;
        }

        // Late bad samples still reset the window above; a later good sample
        // from that same cycle must not erase the failure or count it again.
        if already_counted {
            return;
        }
        self.observe_rollout_baseline(input);
        self.rollout_blocker = match self.rollout_phase {
            ContinuityRolloutPhase::Shadow if self.p95_baseline_ms.is_none() => "baseline-pending",
            ContinuityRolloutPhase::Shadow => "warmup",
            ContinuityRolloutPhase::Canary => "canary",
            ContinuityRolloutPhase::Active => "none",
        };

        let started = *self
            .rollout_started_ms
            .get_or_insert(input.identity.monotonic_ms);
        match self.rollout_phase {
            ContinuityRolloutPhase::Shadow => {
                self.healthy_cycles = self.healthy_cycles.saturating_add(1);
                if self.healthy_cycles >= SHADOW_HEALTHY_CYCLES
                    && input.identity.monotonic_ms.saturating_sub(started) >= SHADOW_MIN_MS
                    && self.p95_baseline_ms.is_some()
                {
                    self.rollout_phase = ContinuityRolloutPhase::Canary;
                    self.rollout_blocker = "canary";
                    self.canary_cases = 0;
                }
            }
            ContinuityRolloutPhase::Canary => {
                self.canary_cases = self.canary_cases.saturating_add(1);
                if self.canary_cases >= CANARY_CASES {
                    self.rollout_phase = ContinuityRolloutPhase::Active;
                    self.rollout_blocker = "none";
                }
            }
            ContinuityRolloutPhase::Active => {}
        }
    }

    fn reset_rollout_evidence(&mut self, now_ms: u64) {
        self.rollout_phase = ContinuityRolloutPhase::Shadow;
        self.rollout_started_ms = Some(now_ms);
        self.healthy_cycles = 0;
        self.canary_cases = 0;
        self.rollout_last_cycle = None;
        self.rollout_blocker = "warmup";
        self.last_media_underruns_total = None;
        self.p95_baseline_ms = None;
        self.p95_baseline_samples.clear();
    }

    fn observe_rollout_baseline(&mut self, input: ContinuityInput) {
        if self.rollout_phase != ContinuityRolloutPhase::Shadow
            || self.p95_baseline_ms.is_some()
            || !matches!(
                self.state,
                ContinuityState::Nominal | ContinuityState::Quiescent
            )
            || !input.p95_cycle_ms.is_finite()
            || input.p95_cycle_ms <= 0.0
            || input.p95_cycle_ms >= 75.0
            || !input.idle_cpu_percent.is_finite()
            || input.idle_cpu_percent >= 1.0
            || input.stutter_risk
            || input.fluidity_degraded
        {
            return;
        }
        if self.p95_baseline_samples.len() == BASELINE_SAMPLES {
            self.p95_baseline_samples.pop_front();
        }
        self.p95_baseline_samples.push_back(input.p95_cycle_ms);
        if self.p95_baseline_samples.len() == BASELINE_SAMPLES {
            let mut sorted: Vec<f64> = self.p95_baseline_samples.iter().copied().collect();
            sorted.sort_by(|left, right| {
                left.partial_cmp(right).unwrap_or(std::cmp::Ordering::Equal)
            });
            self.p95_baseline_ms = Some(sorted[sorted.len() / 2]);
        }
    }

    fn budget(&self, graph: &CapabilityGraph, cycle: u64) -> ContinuityBudget {
        let capability_workers = graph.recommended_cpu_workers().clamp(1, 4);
        let memory_bytes = graph
            .node(CapabilityId::UnifiedMemory)
            .and_then(|node| node.capacity)
            .unwrap_or(8 * 1024 * 1024 * 1024);
        let memory_workers = (memory_bytes / (4 * 1024 * 1024 * 1024)).clamp(1, 4) as usize;
        let nominal_workers = capability_workers.min(memory_workers).max(1);
        let nominal_rss =
            (memory_bytes / 256).clamp(MIN_OPTIONAL_RSS_BYTES, MAX_OPTIONAL_RSS_BYTES);
        let adaptive_budget_enforced = match self.rollout_phase {
            ContinuityRolloutPhase::Shadow => false,
            ContinuityRolloutPhase::Canary => deterministic_canary(cycle),
            ContinuityRolloutPhase::Active => true,
        };

        let (reason_budget_ms, mut max_workers, mut optional_rss_bytes) = match self.state {
            ContinuityState::Nominal => (100, nominal_workers, nominal_rss),
            ContinuityState::Quiescent => (15, 0, 0),
            ContinuityState::Protected => (20, 1, 0),
            ContinuityState::Emergency => (10, 1, 0),
            ContinuityState::Recovery => (20, 1, 0),
        };
        if !adaptive_budget_enforced && self.state == ContinuityState::Quiescent {
            max_workers = nominal_workers;
            optional_rss_bytes = nominal_rss;
        }
        let hard_protected = matches!(
            self.state,
            ContinuityState::Protected | ContinuityState::Emergency | ContinuityState::Recovery
        );
        // Fluidity-risk alone parks disruptive actuation, but must not starve
        // Markov cache prewarm — that speculation is how Apollo tests its own
        // switch predictions on an otherwise calm host.
        let speculation_parked = match self.state {
            ContinuityState::Quiescent => true,
            ContinuityState::Emergency | ContinuityState::Recovery => true,
            ContinuityState::Protected => self.reason != "fluidity-risk",
            ContinuityState::Nominal => false,
        };

        ContinuityBudget {
            state: self.state,
            reason: self.reason.clone(),
            rollout_phase: self.rollout_phase,
            adaptive_budget_enforced,
            reason_budget_ms,
            max_workers,
            optional_rss_bytes,
            persistence_allowed: !hard_protected
                && (self.state != ContinuityState::Quiescent || !adaptive_budget_enforced),
            speculation_allowed: !speculation_parked,
            deep_models_parked: self.state == ContinuityState::Quiescent
                && adaptive_budget_enforced,
            max_soft_actions: 2,
            fallback_poll: Duration::from_secs(10),
        }
    }

    pub fn authorize_root_action(
        &mut self,
        action: &RootAction,
        purpose: AuthorityPurpose,
    ) -> Result<ContinuityPermit, ContinuityBlocker> {
        let risk = ActionRisk::for_purpose(action, purpose);
        if matches!(
            self.state,
            ContinuityState::Protected | ContinuityState::Emergency | ContinuityState::Recovery
        ) && matches!(risk, ActionRisk::Disruptive | ActionRisk::GlobalDisruptive)
        {
            self.counters.blocked_actions = self.counters.blocked_actions.saturating_add(1);
            return Err(ContinuityBlocker::ProtectedState);
        }

        let target_key = action_target_key(action);
        if risk != ActionRisk::Restorative
            && target_key != 0
            && self.modified_targets.contains(&target_key)
        {
            self.counters.blocked_actions = self.counters.blocked_actions.saturating_add(1);
            self.counters.stacked_actions_prevented =
                self.counters.stacked_actions_prevented.saturating_add(1);
            return Err(ContinuityBlocker::TargetAlreadyModified);
        }

        if risk == ActionRisk::SoftReversible {
            if self.soft_actions_this_cycle >= 2 {
                self.counters.blocked_actions = self.counters.blocked_actions.saturating_add(1);
                self.counters.stacked_actions_prevented =
                    self.counters.stacked_actions_prevented.saturating_add(1);
                return Err(ContinuityBlocker::SoftActionBudget);
            }
            self.soft_actions_this_cycle = self.soft_actions_this_cycle.saturating_add(1);
        }

        if risk == ActionRisk::Disruptive {
            if self
                .disruptive_in_flight_until_ms
                .is_some_and(|until| self.identity.monotonic_ms < until)
            {
                self.counters.blocked_actions = self.counters.blocked_actions.saturating_add(1);
                self.counters.stacked_actions_prevented =
                    self.counters.stacked_actions_prevented.saturating_add(1);
                return Err(ContinuityBlocker::DisruptiveSettling);
            }
            self.disruptive_in_flight_until_ms = Some(
                self.identity
                    .monotonic_ms
                    .saturating_add(DISRUPTIVE_SETTLE_MS),
            );
        }

        if risk != ActionRisk::Restorative && target_key != 0 {
            self.modified_targets.insert(target_key);
        }
        Ok(ContinuityPermit {
            identity: self.identity,
            risk,
            target_key,
            action_key: action_fingerprint(action),
            expires_at_ms: self.identity.monotonic_ms.saturating_add(PERMIT_TTL_MS),
        })
    }

    pub fn authorize_direct_effect(
        &mut self,
        risk: ActionRisk,
        target: DirectActionTarget,
        _purpose: AuthorityPurpose,
    ) -> Result<ContinuityPermit, ContinuityBlocker> {
        if target.pid == 0 || (target.start_sec == 0 && target.start_usec == 0) {
            self.counters.blocked_actions = self.counters.blocked_actions.saturating_add(1);
            return Err(ContinuityBlocker::IdentityMismatch);
        }
        if matches!(
            self.state,
            ContinuityState::Protected | ContinuityState::Emergency | ContinuityState::Recovery
        ) && matches!(risk, ActionRisk::Disruptive | ActionRisk::GlobalDisruptive)
        {
            self.counters.blocked_actions = self.counters.blocked_actions.saturating_add(1);
            return Err(ContinuityBlocker::ProtectedState);
        }

        let target_key =
            (u64::from(target.pid) << 32) ^ target.start_sec.rotate_left(13) ^ target.start_usec;
        if risk != ActionRisk::Restorative && self.modified_targets.contains(&target_key) {
            self.counters.blocked_actions = self.counters.blocked_actions.saturating_add(1);
            self.counters.stacked_actions_prevented =
                self.counters.stacked_actions_prevented.saturating_add(1);
            return Err(ContinuityBlocker::TargetAlreadyModified);
        }
        if risk == ActionRisk::SoftReversible {
            if self.soft_actions_this_cycle >= 2 {
                self.counters.blocked_actions = self.counters.blocked_actions.saturating_add(1);
                self.counters.stacked_actions_prevented =
                    self.counters.stacked_actions_prevented.saturating_add(1);
                return Err(ContinuityBlocker::SoftActionBudget);
            }
            self.soft_actions_this_cycle = self.soft_actions_this_cycle.saturating_add(1);
        }
        if risk == ActionRisk::Disruptive {
            if self
                .disruptive_in_flight_until_ms
                .is_some_and(|until| self.identity.monotonic_ms < until)
            {
                self.counters.blocked_actions = self.counters.blocked_actions.saturating_add(1);
                self.counters.stacked_actions_prevented =
                    self.counters.stacked_actions_prevented.saturating_add(1);
                return Err(ContinuityBlocker::DisruptiveSettling);
            }
            self.disruptive_in_flight_until_ms = Some(
                self.identity
                    .monotonic_ms
                    .saturating_add(DISRUPTIVE_SETTLE_MS),
            );
        }
        if risk != ActionRisk::Restorative {
            self.modified_targets.insert(target_key);
        }
        Ok(ContinuityPermit {
            identity: self.identity,
            risk,
            target_key,
            action_key: direct_fingerprint(risk, target_key),
            expires_at_ms: self.identity.monotonic_ms.saturating_add(PERMIT_TTL_MS),
        })
    }

    pub fn corroborate_emergency(
        &mut self,
        identity: ContinuityIdentity,
        evidence: EmergencyEvidence,
    ) -> Option<PurgeAuthority> {
        self.identity = identity;
        // Is there an emergency to act on at all? On a healthy machine the
        // answer is no on every cycle, and that is not a refusal of anything.
        // Counting it as one made `purge_blocked` a second cycle counter:
        // measured on the live daemon 2026-09-05, cycles 12909 / blocked 12908,
        // a constant delta of one. A dashboard reading `B12k` then says nothing
        // an operator can act on.
        let emergency_corroborated = evidence.pressure_sample_fresh
            && (evidence.kernel_critical || evidence.raw_pressure >= CRITICAL_RAW_PRESSURE)
            && evidence.memory_regime.physically_correlated_crisis()
            && evidence.p_oom_30s.is_finite()
            && evidence.p_oom_30s >= CRITICAL_P_OOM_30S;
        if !emergency_corroborated {
            return None;
        }
        // Past here an emergency is corroborated, so every "no" below is a
        // purge Apollo wanted and did not get — which is what the counter name
        // promises.
        if self
            .disruptive_in_flight_until_ms
            .is_some_and(|until| identity.monotonic_ms < until)
        {
            self.counters.purge_blocked = self.counters.purge_blocked.saturating_add(1);
            self.counters.stacked_actions_prevented =
                self.counters.stacked_actions_prevented.saturating_add(1);
            return None;
        }
        if self.purge_authorized_cycle == Some(identity.cycle)
            || self
                .last_purge_at_ms
                .is_some_and(|last| identity.monotonic_ms.saturating_sub(last) < PURGE_COOLDOWN_MS)
            || !matches!(
                self.purge_circuit_state(identity.monotonic_ms),
                PurgeCircuitState::Closed | PurgeCircuitState::HalfOpen
            )
        {
            self.counters.purge_blocked = self.counters.purge_blocked.saturating_add(1);
            return None;
        }

        self.state = ContinuityState::Emergency;
        self.reason = "corroborated-oom-risk".to_string();
        self.stable_since_ms = None;
        self.mint_purge_authority(identity, PurgeAuthorityKind::Emergency)
    }

    pub fn manual_purge_authority(
        &mut self,
        identity: ContinuityIdentity,
    ) -> Option<PurgeAuthority> {
        self.identity = identity;
        let protected = matches!(
            self.state,
            ContinuityState::Protected | ContinuityState::Emergency | ContinuityState::Recovery
        );
        let settling = self
            .disruptive_in_flight_until_ms
            .is_some_and(|until| identity.monotonic_ms < until);
        if protected || settling {
            self.counters.purge_blocked = self.counters.purge_blocked.saturating_add(1);
            if settling {
                self.counters.stacked_actions_prevented =
                    self.counters.stacked_actions_prevented.saturating_add(1);
            }
            return None;
        }
        self.mint_purge_authority(identity, PurgeAuthorityKind::Manual)
    }

    fn mint_purge_authority(
        &mut self,
        identity: ContinuityIdentity,
        kind: PurgeAuthorityKind,
    ) -> Option<PurgeAuthority> {
        if self.purge_authorized_cycle == Some(identity.cycle) {
            return None;
        }
        self.purge_authorized_cycle = Some(identity.cycle);
        self.disruptive_in_flight_until_ms =
            Some(identity.monotonic_ms.saturating_add(DISRUPTIVE_SETTLE_MS));
        let nonce = self.next_purge_nonce;
        self.next_purge_nonce = self.next_purge_nonce.saturating_add(1);
        Some(PurgeAuthority {
            identity,
            kind,
            nonce,
            expires_at_ms: identity.monotonic_ms.saturating_add(PERMIT_TTL_MS),
        })
    }

    pub fn begin_purge_outcome(
        &mut self,
        authority: PurgeAuthority,
        before: ContinuityOutcomeSample,
    ) {
        self.last_purge_at_ms = Some(authority.identity.monotonic_ms);
        self.pending_purge_outcome = Some(PendingPurgeOutcome {
            started_ms: authority.identity.monotonic_ms,
            before,
            samples_emitted: 0,
        });
    }

    pub fn cancel_purge_outcome(&mut self) {
        self.pending_purge_outcome = None;
    }

    pub fn observe_purge_outcome(
        &mut self,
        now_ms: u64,
        after: ContinuityOutcomeSample,
    ) -> Option<ContinuityOutcome> {
        let pending = self.pending_purge_outcome?;
        let horizon_ms = now_ms.saturating_sub(pending.started_ms);
        let sample_bit = if horizon_ms >= 30_000 {
            0b100
        } else if horizon_ms >= 15_000 {
            0b010
        } else if horizon_ms >= 5_000 {
            0b001
        } else {
            0
        };
        if sample_bit == 0 || pending.samples_emitted & sample_bit != 0 {
            return None;
        }
        if let Some(pending) = self.pending_purge_outcome.as_mut() {
            pending.samples_emitted |= sample_bit;
        }
        let harmful = worsened(pending.before.p95_ms, after.p95_ms)
            || worsened(pending.before.jitter_ms, after.jitter_ms)
            || worsened(pending.before.refaults_per_sec, after.refaults_per_sec)
            || after.media_underruns > pending.before.media_underruns;
        let outcome = ContinuityOutcome {
            before: pending.before,
            after,
            harmful,
            horizon_ms,
        };
        self.last_outcome = Some(outcome);
        if horizon_ms >= 30_000 {
            self.pending_purge_outcome = None;
            if harmful {
                self.counters.purge_regressions = self.counters.purge_regressions.saturating_add(1);
                self.purge_circuit_open_until_ms =
                    Some(now_ms.saturating_add(PURGE_CIRCUIT_OPEN_MS));
            } else {
                self.counters.purge_improvements =
                    self.counters.purge_improvements.saturating_add(1);
            }
        }
        Some(outcome)
    }

    pub fn purge_circuit_state(&self, now_ms: u64) -> PurgeCircuitState {
        match self.purge_circuit_open_until_ms {
            Some(until_ms) if now_ms < until_ms => PurgeCircuitState::Open { until_ms },
            Some(_) => PurgeCircuitState::HalfOpen,
            None => PurgeCircuitState::Closed,
        }
    }

    fn reset_cycle_admission(&mut self) {
        self.modified_targets.clear();
        self.soft_actions_this_cycle = 0;
        if self
            .disruptive_in_flight_until_ms
            .is_some_and(|until| self.identity.monotonic_ms >= until)
        {
            self.disruptive_in_flight_until_ms = None;
        }
    }
}

fn protection_reason(graph: &CapabilityGraph, input: ContinuityInput) -> Option<&'static str> {
    if input.identity.capability_revision != graph.revision {
        Some("capability-revision-mismatch")
    } else if !input.pressure_fresh {
        Some("pressure-stale")
    } else if !input.thermal_fresh {
        Some("thermal-stale")
    } else if !input.context_fresh {
        Some("context-stale")
    } else if input.audio_output_overload {
        Some("audio-output-overload")
    } else if input.stutter_risk || input.fluidity_degraded {
        Some("fluidity-risk")
    } else if input.media_active {
        Some("media-active")
    } else if input.game_active || input.visual_contention {
        Some("visual-contention")
    } else if input.interactive_build {
        Some("interactive-build")
    } else {
        None
    }
}

fn deterministic_canary(cycle: u64) -> bool {
    cycle.wrapping_mul(0x9e37_79b9_7f4a_7c15) % 10 == 0
}

fn worsened(before: f64, after: f64) -> bool {
    before.is_finite()
        && after.is_finite()
        && after > before.max(0.1) * 1.10
        && after - before > 0.5
}

fn action_target_key(action: &RootAction) -> u64 {
    action
        .identity_fields()
        .map(|(pid, _, start_sec, start_usec)| {
            (u64::from(pid) << 32) ^ start_sec.rotate_left(13) ^ start_usec
        })
        .unwrap_or(0)
}

fn action_fingerprint(action: &RootAction) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in action.action_class().bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x100_0000_01b3);
    }
    hash ^ action_target_key(action)
}

fn direct_fingerprint(risk: ActionRisk, target_key: u64) -> u64 {
    let discriminator = match risk {
        ActionRisk::Restorative => 1,
        ActionRisk::SoftReversible => 2,
        ActionRisk::Disruptive => 3,
        ActionRisk::GlobalDisruptive => 4,
    };
    target_key ^ (discriminator << 60)
}

#[cfg(test)]
mod durable_guardian_evidence_tests {
    use super::*;

    #[test]
    fn authenticated_durable_evidence_binds_action_purpose_and_issuance_time() {
        let key = [0x5a; 32];
        let action = RootAction::FreezeProcess {
            pid: 77,
            name: "worker".into(),
            reason: "pressure".into(),
            decision_reason: crate::engine::audit_types::DecisionReason::CausalInference,
            start_sec: 10,
            start_usec: 20,
        };
        let permit = ContinuityPermit {
            identity: ContinuityIdentity {
                cycle: 7,
                daemon_epoch: 11,
                capability_revision: 13,
                monotonic_ms: 100,
            },
            risk: ActionRisk::Disruptive,
            target_key: action_target_key(&action),
            action_key: action_fingerprint(&action),
            expires_at_ms: 2_100,
        };
        let evidence =
            permit.durable_evidence_authenticated(&action, AuthorityPurpose::Normal, &key);
        assert_eq!(permit.issued_at_ms(), 100);
        assert!(evidence.starts_with(b"apollo/guardian-mechanical/v1\0"));
        let body_len = evidence.len() - 32;
        let expected = hmac(&key, &evidence[..body_len]);
        assert_eq!(&evidence[body_len..], &expected);
        let changed_purpose =
            permit.durable_evidence_authenticated(&action, AuthorityPurpose::Restore, &key);
        assert_ne!(evidence, changed_purpose);
    }
}

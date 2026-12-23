use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use apollo_engine::engine::daemon_helpers::{
    load_survival_evolution_state, SurvivalEvolutionWriter,
};
use apollo_engine::engine::daemon_state::MetricsState;
use apollo_engine::engine::decision_ledger::{
    ActuatorDecisionOutcome, CycleDecisionEvents, DecisionId, DecisionLifecycle,
    ExecutionDisposition, ReceiptAttribution, ResolvedDecisionEpisode, SurvivalSupportTag,
};
use apollo_engine::engine::evidence::EvidenceCandidate;
use apollo_engine::engine::exploration_scheduler::ActionClass;
use apollo_engine::engine::gpu_imagination::GpuCandidateAdvice;
use apollo_engine::engine::installation_identity::InstallationId;
use apollo_engine::engine::lock_ext::LockRecover;
use apollo_engine::engine::microexperiment_lab::PairGoldRecord;
use apollo_engine::engine::survival_evolution::{
    CensorReason, DecisionDisposition, IncidentKind, IncidentSignal, SafeActionClass, StrategyStep,
    StrategyTiming, SurvivalBlocker, SurvivalEvidenceDecision, SurvivalEvolutionEngine,
    SurvivalEvolutionStatus, SurvivalGoldJoinOutcome, SurvivalHealthSnapshot, SurvivalJobKey,
    SurvivalLifecycle, SurvivalModelAdvice, SurvivalPairGoldObservation, SurvivalSimulationRequest,
    SurvivalSourceAvailability, VerifiedSurvivalSimulation, SURVIVAL_CONTEXT_SCHEMA_VERSION,
    SURVIVAL_MODEL_SOURCE_CAUSAL, SURVIVAL_MODEL_SOURCE_GPU, SURVIVAL_MODEL_SOURCE_MARKOV,
    SURVIVAL_MODEL_SOURCE_MPC, SURVIVAL_MODEL_SOURCE_NARS, SURVIVAL_MODEL_SOURCE_WORLD,
};
use apollo_engine::engine::telemetry_medallion::ActuatorFamily;
use apollo_engine::engine::value_scheduler::{
    CompletionDisposition, JobCompletionStatus, JobId, JobPermit,
};
use apollo_engine::engine::world_model::{UtilityAssessment, UtilityImagined, UtilityPrior};
use apollo_engine::engine::world_state::WorldStateSnapshot;

use crate::daemon_markov_tick::MarkovSurvivalEvidence;

const SURVIVAL_WORKER_CAPACITY: usize = 1;
const SURVIVAL_REQUEST_DEADLINE_MS: u64 = 1_000;
const SURVIVAL_PAIR_GOLD_QUEUE_CAPACITY: usize = 16;
const SURVIVAL_CHECKPOINT_INTERVAL: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct SurvivalWorldEvidence {
    pub available: bool,
    pub utility: f64,
    pub quality: f64,
    pub exact: bool,
    pub veto: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct SurvivalGpuEvidence {
    pub available: bool,
    pub rank_support: f64,
}

/// Numeric-only inputs gathered from results that already exist in the cycle.
/// It has no strings, targets, processes, model handles, or authority.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct SurvivalModelInputs {
    pub interaction_qos_world: SurvivalWorldEvidence,
    pub interactive_io_world: SurvivalWorldEvidence,
    pub temporal_boost_world: SurvivalWorldEvidence,
    pub interaction_qos_gpu: SurvivalGpuEvidence,
    pub interactive_io_gpu: SurvivalGpuEvidence,
    pub temporal_boost_gpu: SurvivalGpuEvidence,
    pub markov: MarkovSurvivalEvidence,
    pub mpc_recommendation: u8,
    pub mpc_urgency: f64,
    /// A finite zero drift is meaningful only when the NARS tracker has
    /// actually produced a current observation.
    pub nars_available: bool,
    pub nars_drift: f64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SurvivalModelAdviceStatus {
    pub last_available_source_mask: u16,
    pub last_consumed_source_mask: u16,
    pub last_decisive_source_mask: u16,
    pub attached_total: u64,
    pub rejected_total: u64,
}

/// Publish the bounded Survival Evolution dashboard snapshot without leaking
/// the shared metrics guard into the caller's cycle scope.
pub fn publish_survival_status(
    metrics: &std::sync::Mutex<MetricsState>,
    status: SurvivalEvolutionStatus,
    advice: SurvivalModelAdviceStatus,
) {
    let mut metrics = metrics.lock_recover();
    metrics.metrics.survival_evolution = status;
    metrics.metrics.survival_model_advice_available_source_mask = advice.last_available_source_mask;
    metrics.metrics.survival_model_advice_consumed_source_mask = advice.last_consumed_source_mask;
    metrics.metrics.survival_model_advice_decisive_source_mask = advice.last_decisive_source_mask;
    metrics.metrics.survival_model_advice_attached_total = advice.attached_total;
    metrics.metrics.survival_model_advice_rejected_total = advice.rejected_total;
}

pub fn exact_world_evidence(assessment: Option<UtilityAssessment>) -> SurvivalWorldEvidence {
    let Some(assessment) = assessment else {
        return SurvivalWorldEvidence::default();
    };
    if !assessment.utility_ema.is_finite() || !assessment.quality.is_finite() {
        return SurvivalWorldEvidence::default();
    }
    SurvivalWorldEvidence {
        available: true,
        utility: assessment.utility_ema,
        quality: assessment.quality,
        exact: true,
        veto: matches!(
            assessment.verdict,
            UtilityImagined::DoNothingDominates { .. }
        ),
    }
}

pub fn boost_family_prior_evidence(prior: Option<UtilityPrior>) -> SurvivalWorldEvidence {
    let Some(prior) = prior else {
        return SurvivalWorldEvidence::default();
    };
    if !prior.utility_ema.is_finite() || !prior.quality.is_finite() {
        return SurvivalWorldEvidence::default();
    }
    SurvivalWorldEvidence {
        available: true,
        utility: prior.utility_ema,
        quality: prior.quality,
        exact: false,
        veto: false,
    }
}

pub fn gpu_survival_evidence(
    forecast: Option<&GpuCandidateAdvice>,
    rank_support: Option<f64>,
) -> SurvivalGpuEvidence {
    let support = rank_support.or_else(|| forecast.map(|forecast| forecast.rank_support));
    let Some(rank_support) = support.filter(|support| support.is_finite()) else {
        return SurvivalGpuEvidence::default();
    };
    SurvivalGpuEvidence {
        available: true,
        rank_support,
    }
}

/// Purely maps numeric input into the core's fixed action slots. It does not
/// inspect the machine, run a model, or perform an action.
pub fn build_survival_model_advice(
    mut advice: SurvivalModelAdvice,
    inputs: SurvivalModelInputs,
) -> SurvivalModelAdvice {
    let mut available_source_mask = 0_u16;
    apply_world_evidence(
        &mut advice,
        SafeActionClass::InteractionQos,
        inputs.interaction_qos_world,
        &mut available_source_mask,
    );
    apply_world_evidence(
        &mut advice,
        SafeActionClass::InteractiveIoRelease,
        inputs.interactive_io_world,
        &mut available_source_mask,
    );
    apply_world_evidence(
        &mut advice,
        SafeActionClass::TemporalBoost,
        inputs.temporal_boost_world,
        &mut available_source_mask,
    );
    apply_gpu_evidence(
        &mut advice,
        SafeActionClass::InteractionQos,
        inputs.interaction_qos_gpu,
        &mut available_source_mask,
    );
    apply_gpu_evidence(
        &mut advice,
        SafeActionClass::InteractiveIoRelease,
        inputs.interactive_io_gpu,
        &mut available_source_mask,
    );
    apply_gpu_evidence(
        &mut advice,
        SafeActionClass::TemporalBoost,
        inputs.temporal_boost_gpu,
        &mut available_source_mask,
    );
    apply_mpc_evidence(&mut advice, inputs, &mut available_source_mask);
    apply_markov_evidence(&mut advice, inputs.markov, &mut available_source_mask);
    if inputs.nars_available && inputs.nars_drift.is_finite() {
        available_source_mask |= SURVIVAL_MODEL_SOURCE_NARS;
        advice.global_nars_drift_q = quantize_unit(inputs.nars_drift);
    }
    // No causal source is set here. A process-wide confidence is not an exact
    // action contract and must remain neutral for survival simulation.
    advice.available_source_mask = available_source_mask & !SURVIVAL_MODEL_SOURCE_CAUSAL;
    advice
}

fn apply_world_evidence(
    advice: &mut SurvivalModelAdvice,
    action: SafeActionClass,
    evidence: SurvivalWorldEvidence,
    available_source_mask: &mut u16,
) {
    if !evidence.available || !evidence.utility.is_finite() || !evidence.quality.is_finite() {
        return;
    }
    *available_source_mask |= SURVIVAL_MODEL_SOURCE_WORLD;
    let slot = advice.action_mut(action);
    slot.source_mask |= SURVIVAL_MODEL_SOURCE_WORLD;
    slot.world_utility_q = quantize_signed(evidence.utility);
    slot.world_quality_q = quantize_unit(evidence.quality);
    slot.world_exact = evidence.exact;
    slot.world_veto = evidence.veto;
}

fn apply_gpu_evidence(
    advice: &mut SurvivalModelAdvice,
    action: SafeActionClass,
    evidence: SurvivalGpuEvidence,
    available_source_mask: &mut u16,
) {
    if !evidence.available || !evidence.rank_support.is_finite() {
        return;
    }
    *available_source_mask |= SURVIVAL_MODEL_SOURCE_GPU;
    let slot = advice.action_mut(action);
    slot.source_mask |= SURVIVAL_MODEL_SOURCE_GPU;
    slot.gpu_tiebreak_q = evidence.rank_support.signum() as i8;
}

fn apply_mpc_evidence(
    advice: &mut SurvivalModelAdvice,
    inputs: SurvivalModelInputs,
    available_source_mask: &mut u16,
) {
    if !inputs.mpc_urgency.is_finite() || inputs.mpc_urgency < 0.5 {
        return;
    }
    let actions: &[SafeActionClass] = match inputs.mpc_recommendation {
        1 => &[
            SafeActionClass::TuneBudget,
            SafeActionClass::ReduceSpeculation,
        ],
        2 => &[
            SafeActionClass::InteractionQos,
            SafeActionClass::TemporalBoost,
        ],
        _ => return,
    };
    *available_source_mask |= SURVIVAL_MODEL_SOURCE_MPC;
    for action in actions {
        let slot = advice.action_mut(*action);
        slot.source_mask |= SURVIVAL_MODEL_SOURCE_MPC;
        slot.mpc_compatibility_q = 1;
    }
}

fn apply_markov_evidence(
    advice: &mut SurvivalModelAdvice,
    evidence: MarkovSurvivalEvidence,
    available_source_mask: &mut u16,
) {
    if !evidence.available
        || !evidence.timing_window_open
        || !evidence.admission_allowed
        || !evidence.acceleration_allowed
        || evidence.confidence_within_30s_q == 0
    {
        return;
    }
    *available_source_mask |= SURVIVAL_MODEL_SOURCE_MARKOV;
    for action in [
        SafeActionClass::InteractionQos,
        SafeActionClass::InteractiveIoRelease,
    ] {
        let slot = advice.action_mut(action);
        slot.source_mask |= SURVIVAL_MODEL_SOURCE_MARKOV;
        slot.markov_transition_q = evidence.confidence_within_30s_q;
    }
}

fn quantize_unit(value: f64) -> u16 {
    if value.is_finite() {
        (value.clamp(0.0, 1.0) * 10_000.0).round() as u16
    } else {
        0
    }
}

fn quantize_signed(value: f64) -> i16 {
    if value.is_finite() {
        (value.clamp(-1.0, 1.0) * 10_000.0).round() as i16
    } else {
        0
    }
}

/// One-cycle, daemon-local advice derived from a recognized Survival strategy.
/// It carries no target, process identity, actuator handle, or authority.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SurvivalPrearmAdvice {
    pub identity: apollo_engine::engine::world_state::WorldIdentity,
    pub generation: u64,
    pub strategy_id: u64,
    pub source_episode_id: Option<u64>,
    pub recurrence_episode_id: u64,
    pub context_match_q: u16,
    pub strategy_uncertainty_q: u16,
    pub advised_cycle: u64,
    pub valid_through_cycle: u64,
    pub cancel_optional: bool,
    pub reduce_speculation: bool,
    pub tune_budget: bool,
    pub interaction_qos_support: bool,
    pub interactive_io_support: bool,
    pub temporal_boost_support: bool,
}

impl SurvivalPrearmAdvice {
    fn from_intent(
        intent: &apollo_engine::engine::survival_evolution::SurvivalStrategyIntent,
        lifecycle: SurvivalLifecycle,
        cycle: u64,
    ) -> Option<Self> {
        let accepts_timing = |timing| match lifecycle {
            SurvivalLifecycle::Active => {
                matches!(timing, StrategyTiming::Immediate | StrategyTiming::Onset)
            }
            SurvivalLifecycle::Recovering => matches!(timing, StrategyTiming::Recovery),
            SurvivalLifecycle::Idle => false,
        };
        let mut advice = Self {
            identity: intent.identity,
            generation: intent.generation,
            strategy_id: intent.strategy_id,
            source_episode_id: intent.source_episode_id,
            recurrence_episode_id: intent.recurrence_episode_id,
            context_match_q: intent.context_match_q,
            strategy_uncertainty_q: intent.strategy_uncertainty_q,
            advised_cycle: cycle,
            valid_through_cycle: cycle.saturating_add(1),
            cancel_optional: false,
            reduce_speculation: false,
            tune_budget: false,
            interaction_qos_support: false,
            interactive_io_support: false,
            temporal_boost_support: false,
        };
        for step in intent
            .permitted_steps
            .iter()
            .filter(|step| accepts_timing(step.timing))
        {
            match step.action_class {
                SafeActionClass::CancelOptionalCompute => advice.cancel_optional = true,
                SafeActionClass::ReduceSpeculation => advice.reduce_speculation = true,
                SafeActionClass::TuneBudget => advice.tune_budget = true,
                SafeActionClass::InteractionQos => advice.interaction_qos_support = true,
                SafeActionClass::InteractiveIoRelease => advice.interactive_io_support = true,
                SafeActionClass::TemporalBoost => advice.temporal_boost_support = true,
            }
        }
        (advice.generation != 0 && advice.has_any_effect()).then_some(advice)
    }

    pub fn has_scheduler_restriction(&self) -> bool {
        self.cancel_optional || self.reduce_speculation || self.tune_budget
    }

    pub fn is_valid_for(
        &self,
        current_identity: apollo_engine::engine::world_state::WorldIdentity,
        cycle: u64,
    ) -> bool {
        self.generation != 0
            && cycle <= self.valid_through_cycle
            && !current_identity.kill_switch
            && !current_identity.sleeping
            && self.identity.accepts_recent_result_for(current_identity, 2)
    }

    /// Creates advisory provenance for an already-admitted action family.
    /// This does not propose, admit, or extend any action by itself.
    pub fn support_tag_for(
        &self,
        installation_id: InstallationId,
        action_class: SafeActionClass,
    ) -> Option<SurvivalSupportTag> {
        let source_episode_id = self.source_episode_id?;
        let supported = match action_class {
            SafeActionClass::InteractionQos => self.interaction_qos_support,
            SafeActionClass::InteractiveIoRelease => self.interactive_io_support,
            SafeActionClass::TemporalBoost => self.temporal_boost_support,
            SafeActionClass::CancelOptionalCompute
            | SafeActionClass::ReduceSpeculation
            | SafeActionClass::TuneBudget => false,
        };
        (supported
            && installation_id.0 != 0
            && self.generation != 0
            && self.strategy_id != 0
            && self.recurrence_episode_id != 0
            && self.advised_cycle != 0
            && self.valid_through_cycle >= self.advised_cycle
            && self.context_match_q <= 10_000
            && self.strategy_uncertainty_q <= 10_000)
            .then_some(SurvivalSupportTag {
                installation_id: installation_id.0,
                daemon_epoch: self.identity.daemon_epoch,
                capability_revision: self.identity.capability_revision,
                session_revision: self.identity.session_revision,
                generation: self.generation,
                strategy_id: self.strategy_id,
                source_episode_id,
                recurrence_episode_id: self.recurrence_episode_id,
                action_class,
                advised_cycle: self.advised_cycle,
                valid_through_cycle: self.valid_through_cycle,
                context_match_q: self.context_match_q,
                strategy_uncertainty_q: self.strategy_uncertainty_q,
            })
    }

    fn has_any_effect(&self) -> bool {
        self.has_scheduler_restriction()
            || self.interaction_qos_support
            || self.interactive_io_support
            || self.temporal_boost_support
    }
}

/// Adds Survival provenance only to one already-created, committed
/// Interaction QoS treatment root. It cannot create, admit, extend, or alter
/// an action; terminal and auxiliary receipts remain untouched.
pub fn annotate_survival_interaction_qos_treatments(
    events: &mut CycleDecisionEvents,
    advice: Option<&SurvivalPrearmAdvice>,
    installation_id: InstallationId,
    current_identity: apollo_engine::engine::world_state::WorldIdentity,
    cycle: u64,
) -> usize {
    let Some(advice) = advice.filter(|advice| advice.is_valid_for(current_identity, cycle)) else {
        return 0;
    };
    let Some(support) = advice.support_tag_for(installation_id, SafeActionClass::InteractionQos)
    else {
        return 0;
    };

    let mut annotated = 0;
    events.for_each_event_mut(|event| {
        if annotated != 0
            || event.outcome != ActuatorDecisionOutcome::Pending
            || event.proposal.survival_support.is_some()
            || !is_interaction_qos_treatment_root(event)
        {
            return;
        }
        event.proposal.survival_support = Some(support.clone());
        annotated = 1;
    });
    annotated
}

fn is_interaction_qos_treatment_root(
    event: &apollo_engine::engine::decision_ledger::ActuatorDecisionEvent,
) -> bool {
    let Some(exploration) = event.proposal.exploration.as_ref() else {
        return false;
    };
    let action_key = event.proposal.action_key.as_str();
    let is_root_key = action_key == "interaction_qos:foreground"
        || action_key
            .strip_prefix("interaction_qos:foreground@")
            .is_some_and(|band| !band.is_empty());
    is_root_key
        && event.correlation_id == Some(exploration.correlation.ledger_correlation_id())
        && exploration.clean_treatment()
        && exploration.family == ActuatorFamily::InteractionQos
        && exploration.key.action_class == ActionClass::InteractionForeground
}

/// Converts already-closed laboratory evidence into the core's numeric
/// Survival contract. `action_key` deliberately has no role here: authority
/// is established only by family, action class, origin and DecisionId.
pub fn survival_pair_gold_observation(
    record: &PairGoldRecord,
    observed_cycle: u64,
) -> SurvivalPairGoldObservation {
    SurvivalPairGoldObservation {
        pair_id: record.id.0,
        origin_installation_id: record.origin.installation_id,
        family: record.family,
        action_class: record.action_class,
        treatment_decision_id: DecisionId(record.treatment_decision_id),
        effect_micros: record.effect_micros,
        effective: record.effective,
        harmful: record.harmful,
        observed_cycle,
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct SurvivalSignalInputs {
    pub memory_active: bool,
    pub real_overflow: bool,
    pub memory_severity: f64,
    pub stutter_active: bool,
    pub stutter_score: f64,
    pub thermal_active: bool,
    pub gpu_throttled: bool,
    pub media_active: bool,
    pub confirmed_zombies: u64,
    pub sources: SurvivalSourceAvailability,
}

/// Maps existing detector outputs into numeric-only incident categories. It
/// intentionally emits nothing for generic hangs, network, or energy because
/// this daemon path has no authoritative degradation detector for them yet.
pub fn normalize_incident_signals(
    input: SurvivalSignalInputs,
    observed_mono_ms: u64,
) -> Vec<IncidentSignal> {
    let mut signals = Vec::with_capacity(6);
    let continuity_active = input.memory_active || input.real_overflow || input.stutter_active;
    let mut push = |kind: IncidentKind, severity: f64, source_hash: u64| {
        if let Ok(signal) = IncidentSignal::new(
            kind,
            severity.clamp(0.0, 1.0) as f32,
            1.0,
            source_hash,
            observed_mono_ms,
        ) {
            signals.push(signal);
        }
    };
    if input.sources.memory && (input.memory_active || input.real_overflow) {
        push(
            IncidentKind::Memory,
            input.memory_severity.max(0.25),
            0x51_01,
        );
    }
    if input.sources.stutter && input.stutter_active {
        // `stutter_score` is the envelope's raw `max_ratio`, not a severity.
        // Clamped straight into [0,1] every ratio at or above 1.0 became a
        // maximum-severity crisis, including ratios below the Guarded trigger.
        // `normalized_stutter_severity` anchors the scale on the detector's own
        // thresholds so severity and risk level cannot drift apart.
        push(
            IncidentKind::Stutter,
            crate::adaptive_stutter::normalized_stutter_severity(input.stutter_score).max(0.25),
            0x51_02,
        );
    }
    if input.sources.thermal && input.thermal_active {
        push(IncidentKind::Thermal, 0.75, 0x51_03);
    }
    if input.sources.gpu && input.gpu_throttled {
        push(IncidentKind::Gpu, 0.75, 0x51_04);
    }
    if input.sources.media && input.media_active && continuity_active {
        push(IncidentKind::Media, 0.50, 0x51_05);
    }
    if input.sources.zombie && input.confirmed_zombies > 0 {
        push(
            IncidentKind::Zombie,
            (input.confirmed_zombies as f64 / 8.0).max(0.25),
            0x51_06,
        );
    }
    signals
}

#[derive(Debug, Clone)]
pub struct SurvivalRuntimeTickInput<'a> {
    pub world: &'a WorldStateSnapshot,
    pub cycle: u64,
    pub monotonic_ms: u64,
    pub p95_ms: f64,
    pub health: SurvivalHealthSnapshot,
    pub signals: &'a [IncidentSignal],
    pub sources: SurvivalSourceAvailability,
    pub permit: Option<JobPermit>,
}

#[derive(Debug, Clone)]
pub struct SurvivalPermitCompletion {
    pub permit: JobPermit,
    pub elapsed_us: u32,
    pub status: JobCompletionStatus,
    /// Physical completion, not the cycle that happened to poll the channel.
    pub completed_at: Instant,
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct SurvivalRuntimeTickOutput {
    pub status: SurvivalEvolutionStatus,
    pub completions: Vec<SurvivalPermitCompletion>,
    pub submitted_total: u64,
    pub dropped_total: u64,
    pub stale_total: u64,
    pub pending_simulation: bool,
    pub prearm_intent_observed: bool,
    pub prearm_advice: Option<SurvivalPrearmAdvice>,
}

#[derive(Debug, Clone)]
struct WorkerResult {
    execution_id: u64,
    key: SurvivalJobKey,
    /// Real completion measured from the ORIGINAL enqueue instant; queue
    /// latency consumes a short-lived deadline too. Poll time is distinct.
    completed_mono_ms: u64,
    completed_at: Instant,
    /// Native microsecond duration: do not truncate before checking the
    /// scheduler's microsecond-denominated execution grant.
    elapsed_us: u32,
    /// None means the physical permit expired or was revoked; no partial
    /// oracle answer or fabricated successful ACK can escape the worker.
    result: Option<VerifiedSurvivalSimulation>,
}

/// One bounded, identity-ordered completion slot. The worker is serial, so a
/// newer execution replaces a cancelled old result rather than being dropped
/// behind it in a full sync_channel(1). This does not ACK either execution.
fn publish_worker_result(mailbox: &Mutex<Option<WorkerResult>>, result: WorkerResult) {
    let mut current = mailbox.lock_recover();
    if current
        .as_ref()
        .is_none_or(|existing| result.execution_id > existing.execution_id)
    {
        *current = Some(result);
    }
}

#[derive(Debug, Clone)]
struct WorkerExecutionGrant {
    execution_id: u64,
    deadline_at: Instant,
    cancelled: Arc<AtomicBool>,
}

impl WorkerExecutionGrant {
    fn live_at(&self, now: Instant) -> bool {
        !self.cancelled.load(Ordering::Acquire) && now < self.deadline_at
    }

    fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
    }
}

enum WorkerCommand {
    Simulate {
        request: Box<SurvivalSimulationRequest>,
        captured_at: Instant,
        grant: WorkerExecutionGrant,
    },
    Shutdown,
}

#[derive(Debug, Clone)]
struct InFlightPermit {
    permit: JobPermit,
    grant: WorkerExecutionGrant,
    submitted_mono_ms: u64,
    deadline_mono_ms: u64,
    /// Which job this permit was granted for. Checked before the permit is
    /// spent, so a late result from a cancelled run cannot consume it.
    key: SurvivalJobKey,
}

/// One verified worker reply, held in memory until the actual scheduler
/// acknowledges its exact running grant. No Survival strategy is persisted
/// or credited before that ACK; historical accepted results are never replayed.
struct AwaitingSimulationAck {
    permit: JobPermit,
    result: VerifiedSurvivalSimulation,
    available_source_mask: u16,
    consumed_source_mask: u16,
    decisive_source_mask: u16,
}

/// Runtime-only evidence awaiting a terminal Ledger projection or Survival
/// episode closure. It is intentionally absent from persisted Survival state.
#[derive(Debug, Clone, PartialEq, Eq)]
struct QueuedSurvivalPairGold {
    identity: apollo_engine::engine::world_state::WorldIdentity,
    generation: u64,
    observation: SurvivalPairGoldObservation,
}

pub struct SurvivalEvolutionRuntime {
    engine: SurvivalEvolutionEngine,
    #[allow(dead_code)]
    checkpoint_path: PathBuf,
    checkpoint_writer: SurvivalEvolutionWriter,
    installation_id: InstallationId,
    capability_revision: u64,
    checkpointed_revision: u64,
    last_checkpoint_attempt: Option<Instant>,
    checkpoint_failures_seen: u64,
    worker_tx: Option<SyncSender<WorkerCommand>>,
    worker_handle: Option<thread::JoinHandle<()>>,
    result_mailbox: Arc<Mutex<Option<WorkerResult>>>,
    in_flight_permit: Option<InFlightPermit>,
    awaiting_scheduler_ack: Option<AwaitingSimulationAck>,
    next_execution_id: u64,
    submitted_total: u64,
    dropped_total: u64,
    stale_total: u64,
    model_advice_status: SurvivalModelAdviceStatus,
    pending_pair_gold: VecDeque<QueuedSurvivalPairGold>,
}

#[derive(Debug, Clone)]
pub struct SurvivalShutdownFlush {
    pub persisted: bool,
    pub worker_stopped: bool,
    pub completions: Vec<SurvivalPermitCompletion>,
}

impl SurvivalEvolutionRuntime {
    pub fn new() -> Self {
        Self::with_engine(
            SurvivalEvolutionEngine::new(),
            PathBuf::from("/tmp/apollo-survival-evolution-test.json"),
            InstallationId::UNKNOWN,
            0,
        )
    }

    pub fn load_or_new(
        path: impl AsRef<Path>,
        installation_id: InstallationId,
        capability_revision: u64,
    ) -> Self {
        let checkpoint_path = path.as_ref().to_path_buf();
        let persisted = load_survival_evolution_state(
            &checkpoint_path,
            installation_id,
            capability_revision,
            SURVIVAL_CONTEXT_SCHEMA_VERSION,
        );
        let engine = SurvivalEvolutionEngine::from_persisted_for_context(
            persisted,
            installation_id,
            capability_revision,
            SURVIVAL_CONTEXT_SCHEMA_VERSION,
        )
        .unwrap_or_default();
        Self::with_engine(
            engine,
            checkpoint_path,
            installation_id,
            capability_revision,
        )
    }

    fn with_engine(
        engine: SurvivalEvolutionEngine,
        checkpoint_path: PathBuf,
        installation_id: InstallationId,
        capability_revision: u64,
    ) -> Self {
        let (worker_tx, worker_rx) = mpsc::sync_channel(SURVIVAL_WORKER_CAPACITY);
        let result_mailbox = Arc::new(Mutex::new(None));
        let worker_results = Arc::clone(&result_mailbox);
        let worker_handle = thread::Builder::new()
            .name("apollo-survival-sim".to_string())
            .spawn(move || {
                while let Ok(command) = worker_rx.recv() {
                    match command {
                        WorkerCommand::Simulate {
                            request,
                            captured_at,
                            grant,
                        } => {
                            let request = *request;
                            let started = Instant::now();
                            let captured_mono_ms = request.captured_mono_ms;
                            let key = SurvivalJobKey::for_request(&request);
                            // Revalidate on the actual worker, not just at
                            // enqueue. A queued expired/revoked permit cannot
                            // start CPU work; long searches check each phase.
                            let mut result =
                                VerifiedSurvivalSimulation::run_guarded(request, || {
                                    grant.live_at(Instant::now())
                                });
                            // Charge the actual worker compute duration, but
                            // deadline liveness includes time in the bounded
                            // queue. A delayed queued job cannot masquerade
                            // as a 2ms completion inside a 6ms grant.
                            let elapsed_us =
                                started.elapsed().as_micros().min(u128::from(u32::MAX)) as u32;
                            let completed_at = Instant::now();
                            let completed_mono_ms = completion_from_capture(
                                captured_mono_ms,
                                captured_at,
                                completed_at,
                            );
                            // The engine checks the budget too, and until now
                            // it had only the receive timestamp to check it
                            // with. Carrying the figure on the result is what
                            // makes the two agree; the engine still clamps it
                            // to the interval it can verify.
                            if !grant.live_at(completed_at) {
                                result = None;
                            }
                            if let Some(result) = result.as_mut() {
                                result.set_completion_time(completed_mono_ms);
                            }
                            publish_worker_result(
                                &worker_results,
                                WorkerResult {
                                    execution_id: grant.execution_id,
                                    key,
                                    completed_mono_ms,
                                    completed_at,
                                    elapsed_us,
                                    result,
                                },
                            );
                        }
                        WorkerCommand::Shutdown => break,
                    }
                }
            })
            .expect("survival simulation worker");
        Self {
            checkpoint_writer: SurvivalEvolutionWriter::new(checkpoint_path.clone()),
            checkpoint_path,
            installation_id,
            capability_revision,
            checkpointed_revision: engine.persistence_revision(),
            last_checkpoint_attempt: None,
            checkpoint_failures_seen: 0,
            engine,
            worker_tx: Some(worker_tx),
            worker_handle: Some(worker_handle),
            result_mailbox,
            in_flight_permit: None,
            awaiting_scheduler_ack: None,
            next_execution_id: 0,
            submitted_total: 0,
            dropped_total: 0,
            stale_total: 0,
            model_advice_status: SurvivalModelAdviceStatus::default(),
            pending_pair_gold: VecDeque::with_capacity(SURVIVAL_PAIR_GOLD_QUEUE_CAPACITY),
        }
    }

    pub fn pending_simulation(&self) -> bool {
        self.engine.pending_simulation_episode_id().is_some()
            && self.in_flight_permit.is_none()
            && self.awaiting_scheduler_ack.is_none()
    }

    /// Pending inventory is not permission to spend a compute slot while
    /// handling another incident. The tick rechecks this after admission.
    pub fn simulation_ready(&self) -> bool {
        self.pending_simulation() && self.engine.status().lifecycle == SurvivalLifecycle::Idle
    }

    pub fn status(&self) -> SurvivalEvolutionStatus {
        self.engine.status()
    }

    pub fn generation(&self) -> u64 {
        self.engine.generation()
    }

    /// Returns a fresh, identity-bound shell only while the engine has the
    /// exact incident frame for this cycle. Callers may fill it solely through
    /// `build_survival_model_advice` and then hand it back to this runtime.
    pub fn model_advice_template(
        &self,
        world: &WorldStateSnapshot,
        cycle: u64,
        monotonic_ms: u64,
    ) -> Option<SurvivalModelAdvice> {
        if self.engine.current_identity() != Some(world.identity)
            || world.identity.kill_switch
            || world.identity.sleeping
            || self.engine.status().lifecycle != SurvivalLifecycle::Active
        {
            return None;
        }
        let episode = self.engine.active_episode()?;
        let latest_mono_ms = episode
            .frames
            .last()
            .map(|frame| frame.monotonic_ms)
            .unwrap_or(episode.started_mono_ms);
        if cycle != episode.last_observed_cycle || monotonic_ms != latest_mono_ms {
            return None;
        }
        Some(SurvivalModelAdvice {
            identity: world.identity,
            generation: self.engine.generation(),
            episode_id: episode.id,
            captured_cycle: cycle,
            captured_mono_ms: monotonic_ms,
            peak_severity_q: episode.peak_severity_q,
            ..SurvivalModelAdvice::default()
        })
    }

    pub fn attach_model_advice(&mut self, advice: SurvivalModelAdvice) -> bool {
        let available_source_mask = advice.available_source_mask;
        let accepted = self.engine.attach_model_advice(advice);
        if accepted {
            self.model_advice_status.last_available_source_mask = available_source_mask;
            self.model_advice_status.attached_total =
                self.model_advice_status.attached_total.saturating_add(1);
            self.checkpoint_if_dirty();
        } else {
            self.model_advice_status.rejected_total =
                self.model_advice_status.rejected_total.saturating_add(1);
        }
        accepted
    }

    pub fn model_advice_status(&self) -> SurvivalModelAdviceStatus {
        self.model_advice_status
    }

    #[allow(dead_code)]
    pub fn accepts_prearm_advice(&self, advice: &SurvivalPrearmAdvice, cycle: u64) -> bool {
        advice.generation == self.engine.generation()
            && cycle <= advice.valid_through_cycle
            && self.engine.current_identity().is_some_and(|identity| {
                advice.identity.accepts_recent_result_for(
                    identity,
                    apollo_engine::engine::survival_evolution::SURVIVAL_PERMIT_FRESHNESS_REVISIONS,
                ) && !identity.kill_switch
                    && !identity.sleeping
            })
    }

    pub fn record_prearm_scheduler_outcome(
        &mut self,
        would_apply: u64,
        applied: u64,
        rejected: u64,
    ) {
        self.engine
            .record_prearm_scheduler_outcome(would_apply, applied, rejected);
    }

    #[allow(dead_code)]
    pub fn checkpoint_path(&self) -> &Path {
        &self.checkpoint_path
    }

    #[allow(dead_code)]
    pub fn checkpoint_dropped_total(&self) -> u64 {
        self.checkpoint_writer.dropped_total()
    }

    #[allow(dead_code)]
    pub fn checkpoint_failure_total(&self) -> u64 {
        self.checkpoint_writer.failure_total()
    }

    pub fn attach_resolved_decisions(
        &mut self,
        world: &WorldStateSnapshot,
        current_cycle: u64,
        decisions: &[ResolvedDecisionEpisode],
    ) {
        self.attach_resolved_decisions_for_identity(world.identity, current_cycle, decisions);
    }

    pub fn attach_resolved_decisions_current(
        &mut self,
        current_cycle: u64,
        decisions: &[ResolvedDecisionEpisode],
    ) {
        if let Some(identity) = self.engine.current_identity() {
            self.attach_resolved_decisions_for_identity(identity, current_cycle, decisions);
        }
    }

    /// Enqueues lab evidence after it has been emitted, but before it is
    /// eligible to affect Survival. The later `process_pending_pair_gold`
    /// call must run after Ledger projection for this cycle.
    pub fn enqueue_pair_gold_records(
        &mut self,
        world: &WorldStateSnapshot,
        observed_cycle: u64,
        records: &[PairGoldRecord],
    ) {
        self.clear_stale_pair_gold(world.identity);
        for record in records {
            self.enqueue_pair_gold_observation(
                world.identity,
                self.engine.generation(),
                survival_pair_gold_observation(record, observed_cycle),
            );
        }
    }

    /// Queue a Lab comparison so C5 can later produce a verdict. The candidate
    /// is not trusted; enqueueing it is not promotion.
    pub fn enqueue_evidence_candidates(
        &mut self,
        world: &WorldStateSnapshot,
        current_cycle: u64,
        candidates: &[EvidenceCandidate],
    ) -> u64 {
        let mut accepted = 0_u64;
        for candidate in candidates {
            accepted = accepted.saturating_add(u64::from(self.engine.enqueue_evidence_candidate(
                candidate.clone(),
                world.identity,
                current_cycle,
            )));
        }
        self.checkpoint_if_dirty();
        accepted
    }

    pub fn evaluate_pending_evidence(
        &mut self,
        world: &WorldStateSnapshot,
    ) -> Vec<SurvivalEvidenceDecision> {
        let decisions = self.engine.evaluate_pending_evidence(world);
        self.checkpoint_if_dirty();
        decisions
    }

    /// Retries bounded evidence only after terminal decisions have been
    /// projected into the core. Pending joins remain runtime-local; rejected
    /// joins are removed, and validated evidence checkpoints the core state.
    pub fn process_pending_pair_gold(&mut self, world: &WorldStateSnapshot, current_cycle: u64) {
        self.clear_stale_pair_gold(world.identity);
        let pending_count = self.pending_pair_gold.len();
        let mut validated = false;
        for _ in 0..pending_count {
            let Some(queued) = self.pending_pair_gold.pop_front() else {
                break;
            };
            if !queued
                .identity
                .accepts_recent_result_for(world.identity, u64::MAX)
                || queued.generation != self.engine.generation()
            {
                continue;
            }
            match self.engine.join_pair_gold(
                self.installation_id,
                current_cycle,
                queued.observation,
            ) {
                SurvivalGoldJoinOutcome::Pending => self.push_pending_pair_gold(queued),
                SurvivalGoldJoinOutcome::Validated => validated = true,
                SurvivalGoldJoinOutcome::Rejected => {}
            }
        }
        if validated {
            self.checkpoint_if_dirty();
        }
    }

    fn enqueue_pair_gold_observation(
        &mut self,
        identity: apollo_engine::engine::world_state::WorldIdentity,
        generation: u64,
        observation: SurvivalPairGoldObservation,
    ) {
        if self.pending_pair_gold.iter().any(|queued| {
            queued.observation.pair_id == observation.pair_id
                || queued.observation.treatment_decision_id == observation.treatment_decision_id
        }) {
            return;
        }
        self.push_pending_pair_gold(QueuedSurvivalPairGold {
            identity,
            generation,
            observation,
        });
    }

    fn push_pending_pair_gold(&mut self, queued: QueuedSurvivalPairGold) {
        if self.pending_pair_gold.len() == SURVIVAL_PAIR_GOLD_QUEUE_CAPACITY {
            self.pending_pair_gold.pop_front();
        }
        self.pending_pair_gold.push_back(queued);
    }

    fn clear_stale_pair_gold(
        &mut self,
        identity: apollo_engine::engine::world_state::WorldIdentity,
    ) {
        let generation = self.engine.generation();
        if self
            .engine
            .current_identity()
            .is_none_or(|current| !identity.accepts_recent_result_for(current, u64::MAX))
        {
            self.pending_pair_gold.clear();
            return;
        }
        self.pending_pair_gold.retain(|queued| {
            queued
                .identity
                .accepts_recent_result_for(identity, u64::MAX)
                && queued.generation == generation
        });
    }

    fn attach_resolved_decisions_for_identity(
        &mut self,
        identity: apollo_engine::engine::world_state::WorldIdentity,
        current_cycle: u64,
        decisions: &[ResolvedDecisionEpisode],
    ) {
        let projected = decisions
            .iter()
            .filter_map(project_resolved_decision)
            .map(
                |decision| apollo_engine::engine::survival_evolution::ProjectedDecision {
                    decision_id: decision.decision_id,
                    disposition: decision.disposition,
                    authority_eligible: decision.authority_eligible,
                    proposed_cycle: decision.proposed_cycle,
                    observed_cycle: decision.observed_cycle,
                    observed_mono_ms: 0,
                    survival_support: decision.survival_support,
                },
            );
        let _ = self.engine.attach_projected_decisions(
            identity,
            self.engine.generation(),
            current_cycle,
            projected,
        );
        self.checkpoint_if_dirty();
    }

    pub fn shutdown_flush(
        &mut self,
        monotonic_ms: u64,
        timeout: Duration,
    ) -> SurvivalShutdownFlush {
        let mut completions = Vec::with_capacity(1);
        self.pending_pair_gold.clear();
        if self.awaiting_scheduler_ack.take().is_some() {
            self.engine.cancel_in_flight_simulation();
        }
        self.cancel_in_flight(monotonic_ms, &mut completions);
        let worker_stopped = self.shutdown_worker(timeout);
        self.engine.invalidate(CensorReason::Shutdown);
        let revision = self.engine.persistence_revision();
        let state = self
            .engine
            .persisted_state_for(self.installation_id, self.capability_revision);
        let flushed = self.checkpoint_writer.flush(state, timeout);
        if flushed {
            self.checkpointed_revision = revision;
        }
        SurvivalShutdownFlush {
            persisted: flushed,
            worker_stopped,
            completions,
        }
    }

    #[cfg(test)]
    pub fn tick(&mut self, input: SurvivalRuntimeTickInput<'_>) -> SurvivalRuntimeTickOutput {
        self.tick_with_scheduler_deadline(input, None)
    }

    /// A permit with no externally witnessed scheduler deadline can observe
    /// its episode but may NOT dispatch an asynchronous simulation.
    #[cfg(test)]
    pub fn tick_with_scheduler_deadline(
        &mut self,
        input: SurvivalRuntimeTickInput<'_>,
        scheduler_deadline_at: Option<Instant>,
    ) -> SurvivalRuntimeTickOutput {
        // Non-live callers have no independently witnessed earlier clock
        // anchor. The actual daemon uses the explicit capture-bound variant.
        self.tick_with_scheduler_deadline_from_capture(input, scheduler_deadline_at, Instant::now())
    }

    /// The physical timestamp paired with input.monotonic_ms is preserved
    /// through dispatch, queue and completion. A scheduler deadline may never
    /// be re-anchored to an earlier model timebase to make late work succeed.
    pub fn tick_with_scheduler_deadline_from_capture(
        &mut self,
        input: SurvivalRuntimeTickInput<'_>,
        scheduler_deadline_at: Option<Instant>,
        captured_at: Instant,
    ) -> SurvivalRuntimeTickOutput {
        let mut completions = Vec::with_capacity(2);
        // The caller must consume the scheduler ACK during the same cycle.
        // Lost callbacks cannot carry authority into an unrelated owner tick.
        self.discard_unacknowledged_result();
        self.poll_prior_result(input.world, input.monotonic_ms, &mut completions);
        // A dropped worker/channel response must not keep the sole simulation
        // permit held forever. Any late reply still fails the exact job key.
        if self
            .in_flight_permit
            .as_ref()
            .is_some_and(|in_flight| input.monotonic_ms > in_flight.deadline_mono_ms)
        {
            self.cancel_in_flight(input.monotonic_ms, &mut completions);
            self.stale_total = self.stale_total.saturating_add(1);
        }

        self.engine.observe_associative_shadow(
            input.world,
            input.monotonic_ms,
            input.sources,
            input.signals,
        );

        let observation = self.engine.observe_at_cycle_with_health(
            input.world,
            input.cycle,
            input.monotonic_ms,
            input.signals,
            input.p95_ms as f32,
            Some(input.health),
        );
        self.clear_stale_pair_gold(input.world.identity);
        let active_or_recovering = matches!(
            observation.status.lifecycle,
            SurvivalLifecycle::Active | SurvivalLifecycle::Recovering
        );
        if active_or_recovering
            || self.engine.health_regression_this_cycle()
            || input.world.identity.kill_switch
            || input.world.identity.sleeping
        {
            // A worker may have finished before this incident was observed.
            // Its ACK is not authority to insert a strategy during a newly
            // active/recovering incident, even with an identical world token.
            self.discard_unacknowledged_result();
            self.cancel_in_flight(input.monotonic_ms, &mut completions);
        }

        if let Some(permit) = input.permit {
            if active_or_recovering
                || self.engine.health_regression_this_cycle()
                || input.world.identity.kill_switch
                || input.world.identity.sleeping
                || self.in_flight_permit.is_some()
            {
                completions.push(cancelled_completion(permit, None, input.monotonic_ms));
            } else if let Some(deadline_mono_ms) = simulation_deadline_for_permit(
                &permit,
                input.world,
                self.engine.generation(),
                Instant::now()
                    .checked_duration_since(captured_at)
                    .and_then(|elapsed| {
                        input.monotonic_ms.checked_add(
                            elapsed
                                .as_micros()
                                .saturating_add(999)
                                .saturating_div(1_000)
                                .min(u128::from(u64::MAX)) as u64,
                        )
                    })
                    .unwrap_or(u64::MAX),
                scheduler_deadline_at
                    .and_then(|deadline| deadline.checked_duration_since(Instant::now()))
                    .map(|left| left.as_micros().min(u128::from(u64::MAX)) as u64)
                    .unwrap_or(0),
            ) {
                if let Some(request) = self.engine.take_simulation_request(
                    input.world,
                    input.monotonic_ms,
                    deadline_mono_ms,
                    &simulation_candidates(),
                ) {
                    let submitted_key = SurvivalJobKey::for_request(&request);
                    let enqueued_at = Instant::now();
                    let grant_still_live = scheduler_deadline_at
                        .and_then(|deadline| deadline.checked_duration_since(enqueued_at))
                        .is_some_and(|remaining| remaining >= Duration::from_millis(1));
                    let grant = self.next_execution_id.checked_add(1).and_then(|id| {
                        scheduler_deadline_at.map(|deadline_at| WorkerExecutionGrant {
                            execution_id: id,
                            deadline_at,
                            cancelled: Arc::new(AtomicBool::new(false)),
                        })
                    });
                    match self
                        .worker_tx
                        .as_ref()
                        .filter(|_| grant_still_live)
                        .zip(grant.as_ref())
                        .map(|(worker_tx, grant)| {
                            worker_tx.try_send(WorkerCommand::Simulate {
                                request: Box::new(request),
                                captured_at,
                                grant: grant.clone(),
                            })
                        }) {
                        Some(Ok(())) => {
                            let grant = grant.expect("worker dispatch requires live grant");
                            self.next_execution_id = grant.execution_id;
                            self.in_flight_permit = Some(InFlightPermit {
                                permit,
                                grant,
                                submitted_mono_ms: input.monotonic_ms,
                                deadline_mono_ms,
                                key: submitted_key,
                            });
                            self.submitted_total = self.submitted_total.saturating_add(1);
                        }
                        Some(Err(TrySendError::Full(_) | TrySendError::Disconnected(_))) | None => {
                            self.engine.cancel_in_flight_simulation();
                            self.dropped_total = self.dropped_total.saturating_add(1);
                            completions.push(cancelled_completion(
                                permit,
                                None,
                                input.monotonic_ms,
                            ));
                        }
                    }
                } else {
                    completions.push(cancelled_completion(permit, None, input.monotonic_ms));
                }
            } else {
                completions.push(cancelled_completion(permit, None, input.monotonic_ms));
            }
        }

        let blocker = if input.world.identity.kill_switch {
            SurvivalBlocker::KillSwitch
        } else if input.world.identity.sleeping {
            SurvivalBlocker::Sleeping
        } else if self.engine.health_regression_this_cycle() {
            SurvivalBlocker::HealthRegression
        } else if matches!(self.engine.status().lifecycle, SurvivalLifecycle::Active) {
            SurvivalBlocker::ActiveIncident
        } else if matches!(
            self.engine.status().lifecycle,
            SurvivalLifecycle::Recovering
        ) {
            SurvivalBlocker::Recovering
        } else if self.in_flight_permit.is_some() {
            SurvivalBlocker::WorkerBusy
        } else if self.engine.pending_simulation_episode_id().is_none() {
            SurvivalBlocker::NoClosedEpisode
        } else {
            SurvivalBlocker::ShadowWarmup
        };
        self.engine
            .record_observation_metadata(input.cycle, input.sources, blocker);
        self.checkpoint_if_dirty();
        let prearm_advice = observation.prearm_intent.as_ref().and_then(|intent| {
            SurvivalPrearmAdvice::from_intent(intent, observation.status.lifecycle, input.cycle)
        });
        SurvivalRuntimeTickOutput {
            status: self.engine.status(),
            completions,
            submitted_total: self.submitted_total,
            dropped_total: self.dropped_total,
            stale_total: self.stale_total,
            pending_simulation: self.pending_simulation(),
            prearm_intent_observed: observation.prearm_intent.is_some(),
            prearm_advice,
        }
    }

    fn poll_prior_result(
        &mut self,
        _world: &WorldStateSnapshot,
        monotonic_ms: u64,
        completions: &mut Vec<SurvivalPermitCompletion>,
    ) {
        let received = self.result_mailbox.lock_recover().take();
        match received {
            Some(worker) => {
                // Compare the key before spending anything. This used to take
                // the permit first: a late result from a cancelled run would
                // then consume the permit belonging to a *newer* job — the old
                // result was rejected as stale, but the fresh permit had
                // already been taken and closed as cancelled, and the work it
                // was granted for could never complete.
                if self.in_flight_permit.as_ref().is_none_or(|in_flight| {
                    in_flight.key != worker.key
                        || in_flight.grant.execution_id != worker.execution_id
                }) {
                    self.stale_total = self.stale_total.saturating_add(1);
                    return;
                }
                let Some(in_flight) = self.in_flight_permit.take() else {
                    self.dropped_total = self.dropped_total.saturating_add(1);
                    return;
                };
                let Some(result) = worker.result else {
                    self.engine.cancel_in_flight_simulation();
                    self.stale_total = self.stale_total.saturating_add(1);
                    completions.push(SurvivalPermitCompletion {
                        permit: in_flight.permit,
                        completed_at: worker.completed_at,
                        elapsed_us: worker.elapsed_us,
                        status: JobCompletionStatus::Cancelled,
                    });
                    return;
                };
                let available_source_mask = result.result().available_source_mask;
                let consumed_source_mask = result.result().consumed_source_mask;
                let decisive_source_mask = result.result().decisive_source_mask;
                let execution_within_grant = worker.completed_mono_ms <= in_flight.deadline_mono_ms
                    && worker.completed_mono_ms >= in_flight.submitted_mono_ms
                    && worker.completed_at <= in_flight.grant.deadline_at
                    && !in_flight.grant.cancelled.load(Ordering::Acquire)
                    && u64::from(worker.elapsed_us)
                        <= in_flight
                            .permit
                            .deadline_mono_us
                            .saturating_sub(in_flight.permit.submitted_mono_us);
                if execution_within_grant {
                    self.awaiting_scheduler_ack = Some(AwaitingSimulationAck {
                        permit: in_flight.permit.clone(),
                        result,
                        available_source_mask,
                        consumed_source_mask,
                        decisive_source_mask,
                    });
                } else {
                    self.engine.cancel_in_flight_simulation();
                    self.stale_total = self.stale_total.saturating_add(1);
                }
                completions.push(SurvivalPermitCompletion {
                    permit: in_flight.permit,
                    completed_at: worker.completed_at,
                    // Charge exact measured worker duration to the same
                    // microsecond grant the scheduler issued before execution.
                    elapsed_us: worker.elapsed_us,
                    status: if execution_within_grant {
                        JobCompletionStatus::Succeeded
                    } else {
                        JobCompletionStatus::TimedOut
                    },
                });
            }
            None if self
                .worker_handle
                .as_ref()
                .is_some_and(|handle| handle.is_finished()) =>
            {
                self.cancel_in_flight(monotonic_ms, completions);
            }
            None => {}
        }
    }

    /// A worker's completion is not an engine-accepted strategy. The main
    /// daemon first consumes the exact scheduler permit and passes the actual
    /// disposition back here. Any missing/mismatching ACK cancels the in-flight
    /// result and requeues the previously closed episode for a future permit.
    pub fn finalize_scheduler_ack(
        &mut self,
        permit: &JobPermit,
        disposition: CompletionDisposition,
        world: Option<&WorldStateSnapshot>,
        monotonic_ms: u64,
    ) -> bool {
        if self
            .awaiting_scheduler_ack
            .as_ref()
            .is_none_or(|pending| pending.permit != *permit)
        {
            return false;
        }
        let Some(pending) = self.awaiting_scheduler_ack.take() else {
            return false;
        };
        if disposition != CompletionDisposition::Accepted
            || world.is_none_or(|snapshot| {
                snapshot.identity.kill_switch
                    || snapshot.identity.sleeping
                    || self.engine.current_identity() != Some(snapshot.identity)
                    || self.engine.generation() != pending.result.result().generation
                    || !matches!(self.engine.status().lifecycle, SurvivalLifecycle::Idle)
                    || self.engine.health_regression_this_cycle()
            })
        {
            self.engine.cancel_in_flight_simulation();
            self.stale_total = self.stale_total.saturating_add(1);
            return false;
        }
        let accepted = self.engine.accept_verified_simulation(
            world.expect("world existence checked above"),
            monotonic_ms,
            pending.result,
        );
        if accepted {
            self.model_advice_status.last_available_source_mask = pending.available_source_mask;
            self.model_advice_status.last_consumed_source_mask = pending.consumed_source_mask;
            self.model_advice_status.last_decisive_source_mask = pending.decisive_source_mask;
            self.checkpoint_if_dirty();
        } else {
            self.stale_total = self.stale_total.saturating_add(1);
        }
        accepted
    }

    fn cancel_in_flight(
        &mut self,
        monotonic_ms: u64,
        completions: &mut Vec<SurvivalPermitCompletion>,
    ) {
        if let Some(in_flight) = self.in_flight_permit.take() {
            in_flight.grant.cancel();
            self.engine.cancel_in_flight_simulation();
            completions.push(cancelled_completion(
                in_flight.permit,
                Some(in_flight.submitted_mono_ms),
                monotonic_ms,
            ));
        }
    }

    fn discard_unacknowledged_result(&mut self) {
        if self.awaiting_scheduler_ack.take().is_some() {
            self.engine.cancel_in_flight_simulation();
            self.stale_total = self.stale_total.saturating_add(1);
        }
    }

    fn shutdown_worker(&mut self, timeout: Duration) -> bool {
        if let Some(worker_tx) = self.worker_tx.take() {
            let _ = worker_tx.try_send(WorkerCommand::Shutdown);
        }
        let Some(worker_handle) = self.worker_handle.take() else {
            return true;
        };
        let started = Instant::now();
        while !worker_handle.is_finished() && started.elapsed() < timeout {
            thread::sleep(Duration::from_millis(1));
        }
        if worker_handle.is_finished() {
            worker_handle.join().is_ok()
        } else {
            self.worker_handle = Some(worker_handle);
            false
        }
    }

    fn checkpoint_if_dirty(&mut self) {
        self.checkpoint_if_dirty_at(Instant::now());
    }

    fn checkpoint_if_dirty_at(&mut self, now: Instant) -> bool {
        let revision = self.engine.persistence_revision();
        let failures = self.checkpoint_writer.failure_total();
        if revision == self.checkpointed_revision && failures == self.checkpoint_failures_seen {
            return false;
        }
        // Dirty state can advance on every frame. Coalesce it before cloning
        // or serializing; shutdown_flush still persists the final state.
        if self
            .last_checkpoint_attempt
            .is_some_and(|last| now.saturating_duration_since(last) < SURVIVAL_CHECKPOINT_INTERVAL)
        {
            return false;
        }
        // Ask for the slot before building the thing that would fill it.
        // `persisted_state_for` clones the engine's whole persisted state and
        // the writer then compacts it; doing that first meant every dirty
        // cycle with a busy writer paid for both and discarded both.
        self.last_checkpoint_attempt = Some(now);
        let Some(reservation) = self.checkpoint_writer.try_reserve_checkpoint() else {
            return false;
        };
        let state = self
            .engine
            .persisted_state_for(self.installation_id, self.capability_revision);
        if reservation.submit(state) {
            self.checkpointed_revision = revision;
            // A failure reported after submission must keep this revision
            // eligible for retry even when no new observations arrive.
            self.checkpoint_failures_seen = failures;
            true
        } else {
            false
        }
    }
}

impl Default for SurvivalEvolutionRuntime {
    fn default() -> Self {
        Self::new()
    }
}

fn elapsed_since_submission_us(submitted_mono_ms: u64, now_mono_ms: u64) -> u32 {
    now_mono_ms
        .saturating_sub(submitted_mono_ms)
        .saturating_mul(1_000)
        .min(u64::from(u32::MAX)) as u32
}

/// Preserve the entire source-capture → prequeue → queue → worker interval.
/// Counting only from enqueue backdates a delayed physical completion.
fn completion_from_capture(
    captured_mono_ms: u64,
    captured_at: Instant,
    completed_at: Instant,
) -> u64 {
    let Some(duration) = completed_at.checked_duration_since(captured_at) else {
        return u64::MAX;
    };
    captured_mono_ms.saturating_add(
        duration
            .as_micros()
            .saturating_add(999)
            .saturating_div(1_000)
            .min(u128::from(u64::MAX)) as u64,
    )
}

/// The scheduler, not Survival, owns the optional work budget. Never turn a
/// 6ms grant into a 1s execution window. Floor to whole milliseconds so that
/// there is no positive rounding that could authorize excess work.
fn simulation_deadline_for_permit(
    permit: &JobPermit,
    world: &WorldStateSnapshot,
    generation: u64,
    submitted_mono_ms: u64,
    remaining_grant_us: u64,
) -> Option<u64> {
    if !permit.should_execute
        || permit.job != JobId::SurvivalSimulation
        // The near-dispatch issuer checks this FULL world identity. The
        // asynchronous receiver must do the same before starting any worker:
        // an otherwise same-epoch permit from a previous revision, thermal
        // envelope or PID census is not an executable grant.
        || !apollo_engine::engine::optional_admission::permit_matches(
            world.identity,
            permit.identity(),
        )
        || world.identity.kill_switch
        || world.identity.sleeping
        || permit.generation == 0
        || permit.model_revision != generation
    {
        return None;
    }
    let budget_ms = permit
        .deadline_mono_us
        .checked_sub(permit.submitted_mono_us)?
        .min(remaining_grant_us)
        / 1_000;
    if budget_ms == 0 {
        return None;
    }
    submitted_mono_ms.checked_add(budget_ms.min(SURVIVAL_REQUEST_DEADLINE_MS))
}

fn cancelled_completion(
    permit: JobPermit,
    submitted_mono_ms: Option<u64>,
    now_mono_ms: u64,
) -> SurvivalPermitCompletion {
    SurvivalPermitCompletion {
        permit,
        elapsed_us: submitted_mono_ms
            .map(|submitted| elapsed_since_submission_us(submitted, now_mono_ms))
            .unwrap_or(0),
        status: JobCompletionStatus::Cancelled,
        completed_at: Instant::now(),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ResolvedDecisionProjection {
    decision_id: DecisionId,
    disposition: DecisionDisposition,
    authority_eligible: bool,
    proposed_cycle: u64,
    observed_cycle: u64,
    survival_support: Option<SurvivalSupportTag>,
}

fn project_resolved_decision(
    episode: &ResolvedDecisionEpisode,
) -> Option<ResolvedDecisionProjection> {
    let (disposition, observed_cycle) = if let Some(receipt) = episode.envelope.receipt.as_ref() {
        (
            receipt_disposition(receipt.disposition),
            receipt.observed_cycle,
        )
    } else {
        (
            terminal_decision_disposition(episode.envelope.lifecycle)?,
            episode.settled_cycle,
        )
    };
    Some(ResolvedDecisionProjection {
        decision_id: episode.id,
        disposition,
        authority_eligible: projected_authority_eligible(episode, disposition),
        proposed_cycle: episode.envelope.proposed_cycle,
        observed_cycle,
        survival_support: episode.envelope.survival_support.clone(),
    })
}

fn projected_authority_eligible(
    episode: &ResolvedDecisionEpisode,
    disposition: DecisionDisposition,
) -> bool {
    // A saved terminal receipt can remain descriptive even after restore
    // detects conflicting owners of its DecisionId. It cannot regain causal
    // component authority through a stale Applied flag or Reverted receipt.
    if !episode.coherent_terminal_receipt() {
        return false;
    }
    match disposition {
        DecisionDisposition::Applied => episode.authority_eligible
            && episode.envelope.lifecycle == DecisionLifecycle::Applied
            && episode.envelope.receipt.as_ref().is_some_and(|receipt| {
                receipt.disposition == ExecutionDisposition::Applied
                    && receipt
                        .attribution
                        .as_ref()
                        .is_some_and(ReceiptAttribution::grants_local_authority)
            })
            && episode.envelope.exploration.as_ref().is_none_or(
                apollo_engine::engine::exploration_scheduler::ExplorationMetadata::clean_treatment,
            ),
        // `Reverted` says the OWNER reported an undo, not that every mutated
        // effect was verified restored or that a parent Applied DecisionId
        // and independent recovery measurement have been authenticated. The
        // Ledger intentionally retains local recoveries as empirical records,
        // but a clean ExplorationMetadata + local receipt alone is NOT an
        // EffectLedger or broker ACK. The Survival component authority path
        // lacks the exact per-effect parent/restore join; keep these terminal
        // recoveries descriptive until that join exists instead of upgrading
        // a partial/standalone Reverted into causal support after a restart.
        DecisionDisposition::Reverted => false,
        DecisionDisposition::Blocked
        | DecisionDisposition::Failed
        | DecisionDisposition::NoOp
        | DecisionDisposition::Rejected
        | DecisionDisposition::Vetoed
        | DecisionDisposition::Expired
        | DecisionDisposition::Settled => false,
    }
}

fn receipt_disposition(disposition: ExecutionDisposition) -> DecisionDisposition {
    match disposition {
        ExecutionDisposition::Applied => DecisionDisposition::Applied,
        ExecutionDisposition::Blocked => DecisionDisposition::Blocked,
        ExecutionDisposition::Failed => DecisionDisposition::Failed,
        ExecutionDisposition::NoOp => DecisionDisposition::NoOp,
        ExecutionDisposition::Reverted => DecisionDisposition::Reverted,
    }
}

fn terminal_decision_disposition(lifecycle: DecisionLifecycle) -> Option<DecisionDisposition> {
    Some(match lifecycle {
        DecisionLifecycle::Applied => DecisionDisposition::Applied,
        DecisionLifecycle::Blocked => DecisionDisposition::Blocked,
        DecisionLifecycle::Failed => DecisionDisposition::Failed,
        DecisionLifecycle::NoOp => DecisionDisposition::NoOp,
        DecisionLifecycle::Reverted => DecisionDisposition::Reverted,
        DecisionLifecycle::Rejected => DecisionDisposition::Rejected,
        DecisionLifecycle::Vetoed => DecisionDisposition::Vetoed,
        DecisionLifecycle::Expired => DecisionDisposition::Expired,
        DecisionLifecycle::Settled | DecisionLifecycle::Proposed | DecisionLifecycle::Executing => {
            return None
        }
    })
}

fn simulation_candidates() -> [StrategyStep; 6] {
    [
        StrategyStep::new(
            SafeActionClass::CancelOptionalCompute,
            StrategyTiming::Immediate,
            8_000,
            2_000,
        ),
        StrategyStep::new(
            SafeActionClass::ReduceSpeculation,
            StrategyTiming::Immediate,
            8_000,
            2_000,
        ),
        StrategyStep::new(
            SafeActionClass::TuneBudget,
            StrategyTiming::Onset,
            6_000,
            2_000,
        ),
        StrategyStep::new(
            SafeActionClass::InteractionQos,
            StrategyTiming::Onset,
            5_000,
            1_000,
        ),
        StrategyStep::new(
            SafeActionClass::InteractiveIoRelease,
            StrategyTiming::Onset,
            5_000,
            1_000,
        ),
        StrategyStep::new(
            SafeActionClass::TemporalBoost,
            StrategyTiming::Recovery,
            4_000,
            1_000,
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use apollo_engine::engine::cycle_snapshot::SnapshotId;
    use apollo_engine::engine::daemon_helpers::load_survival_evolution_state;
    use apollo_engine::engine::decision_ledger::{
        ActuatorDecisionEvent, DecisionEnvelope, ExecutionReceipt, ReceiptAttribution,
    };
    use apollo_engine::engine::exploration_scheduler::{
        ExplorationArm, ExplorationContext, ExplorationKey, ExplorationMetadata, ExplorationMode,
        ExplorationOrigin, HardwareIdentity, ProbeCorrelation,
    };
    use apollo_engine::engine::installation_identity::InstallationId;
    use apollo_engine::engine::microexperiment_lab::{PairGoldRecord, PairId};
    use apollo_engine::engine::survival_evolution::{
        CensorReason, EpisodeClosure, SurvivalModelAdvice, SURVIVAL_CONTEXT_SCHEMA_VERSION,
        SURVIVAL_MODEL_SOURCE_CAUSAL, SURVIVAL_MODEL_SOURCE_GPU, SURVIVAL_MODEL_SOURCE_MARKOV,
        SURVIVAL_MODEL_SOURCE_MPC, SURVIVAL_MODEL_SOURCE_NARS, SURVIVAL_MODEL_SOURCE_WORLD,
    };
    use apollo_engine::engine::world_state::{FeatureStore, WorldIdentity, WorldStateSnapshot};

    #[test]
    fn publishing_status_releases_the_metrics_lock() {
        let metrics =
            std::sync::Mutex::new(apollo_engine::engine::daemon_state::MetricsState::default());

        publish_survival_status(
            &metrics,
            SurvivalEvolutionStatus::default(),
            SurvivalModelAdviceStatus::default(),
        );

        assert!(metrics.try_lock().is_ok());
    }

    #[test]
    fn pending_survival_work_waits_for_recovery_before_requesting_a_permit() {
        let directory = tempfile::tempdir().unwrap();
        let mut runtime = SurvivalEvolutionRuntime::load_or_new(
            directory.path().join("survival.json"),
            InstallationId(77),
            3,
        );
        assert!(!runtime.simulation_ready());
        let recovery = apollo_engine::engine::survival_evolution::RECOVERY_MS;
        let signal = IncidentSignal::new(IncidentKind::Memory, 0.9, 1.0, 9, 10).unwrap();
        for (cycle, mono, active) in [
            (1, 10, true),
            (2, 11, false),
            (3, 11 + recovery, false),
            (4, 12 + recovery, true),
            (5, 13 + recovery, false),
            (6, 13 + 2 * recovery, false),
        ] {
            let snapshot = world(cycle);
            let signals = if active {
                std::slice::from_ref(&signal)
            } else {
                &[]
            };
            runtime.tick(SurvivalRuntimeTickInput {
                world: &snapshot,
                cycle,
                monotonic_ms: mono,
                p95_ms: 30.0,
                health: SurvivalHealthSnapshot::default(),
                signals,
                sources: SurvivalSourceAvailability::default(),
                permit: None,
            });
            if cycle == 3 || cycle == 6 {
                assert!(runtime.pending_simulation());
                assert!(runtime.simulation_ready());
            } else {
                assert!(!runtime.simulation_ready());
            }
        }
    }

    fn world(revision: u64) -> WorldStateSnapshot {
        WorldStateSnapshot::new(
            WorldIdentity {
                daemon_epoch: 9,
                revision,
                workload_id: 11,
                capability_revision: 3,
                thermal_revision: 5,
                process_revision: 7,
                session_revision: 13,
                kill_switch: false,
                sleeping: false,
            },
            revision,
            FeatureStore::try_new(1, vec![0.2]).unwrap(),
        )
        .unwrap()
    }

    fn committed_interaction_treatment() -> ExplorationMetadata {
        ExplorationMetadata {
            correlation: ProbeCorrelation(71),
            family: ActuatorFamily::InteractionQos,
            key: ExplorationKey {
                family: ActuatorFamily::InteractionQos,
                mode: ExplorationMode::Treatment,
                arm: ExplorationArm::InteractionQosStandard,
                action_class: ActionClass::InteractionForeground,
                context: ExplorationContext::Interactive,
            },
            arm: ExplorationArm::InteractionQosStandard,
            treatment: true,
            committed: true,
            cancelled: None,
        }
    }

    fn active_qos_advice(cycle: u64) -> SurvivalPrearmAdvice {
        SurvivalPrearmAdvice {
            identity: world(1).identity,
            generation: 3,
            strategy_id: 7,
            source_episode_id: Some(11),
            recurrence_episode_id: 13,
            context_match_q: 9_000,
            strategy_uncertainty_q: 1_000,
            advised_cycle: cycle,
            valid_through_cycle: cycle.saturating_add(1),
            cancel_optional: false,
            reduce_speculation: false,
            tune_budget: false,
            interaction_qos_support: true,
            interactive_io_support: false,
            temporal_boost_support: false,
        }
    }

    fn interaction_treatment_event(
        action_key: &str,
        outcome: ActuatorDecisionOutcome,
        metadata: ExplorationMetadata,
    ) -> ActuatorDecisionEvent {
        ActuatorDecisionEvent::local(action_key, "pid:42", 41, outcome, "qos", "treatment root")
            .with_expiry(43)
            .with_exploration(metadata)
    }

    fn pair_gold_record(action_key: &str) -> PairGoldRecord {
        PairGoldRecord {
            id: PairId(81),
            origin: ExplorationOrigin {
                installation_id: 77,
                hardware: HardwareIdentity {
                    p_core_count: 4,
                    e_core_count: 4,
                    ram_gib: 16,
                },
            },
            family: ActuatorFamily::InteractionQos,
            action_class: ActionClass::InteractionForeground,
            action_key: action_key.to_string(),
            stratum_hash: 11,
            control_decision_id: 700,
            treatment_decision_id: 701,
            effect_micros: 17,
            effective: true,
            harmful: false,
            prospective_partition: None,
        }
    }

    fn pair_gold_observation(pair_id: u128) -> SurvivalPairGoldObservation {
        SurvivalPairGoldObservation {
            pair_id,
            origin_installation_id: 77,
            family: ActuatorFamily::InteractionQos,
            action_class: ActionClass::InteractionForeground,
            treatment_decision_id: DecisionId(701),
            effect_micros: 17,
            effective: true,
            harmful: false,
            observed_cycle: 1,
        }
    }

    fn pair_gold_runtime() -> SurvivalEvolutionRuntime {
        SurvivalEvolutionRuntime::with_engine(
            SurvivalEvolutionEngine::new(),
            std::path::PathBuf::from("/tmp/apollo-survival-pair-gold-test.json"),
            InstallationId(77),
            3,
        )
    }

    #[test]
    fn survival_annotation_tags_only_one_committed_qos_treatment_root() {
        let advice = active_qos_advice(41);
        let mut events = CycleDecisionEvents::default();
        assert!(events.push(interaction_treatment_event(
            "interaction_qos:foreground@standard",
            ActuatorDecisionOutcome::Pending,
            committed_interaction_treatment(),
        )));
        let before = events.as_slice()[0].clone();
        // Main annotates after sealing the bounded cycle buffer and before
        // Ledger ingestion; sealing must not make an existing root mutable by
        // capacity or identity rules.
        let _ = events.seal_overflow_summary(41);

        assert_eq!(
            annotate_survival_interaction_qos_treatments(
                &mut events,
                Some(&advice),
                InstallationId(77),
                world(1).identity,
                41,
            ),
            1
        );

        let expected_tag = advice
            .support_tag_for(InstallationId(77), SafeActionClass::InteractionQos)
            .expect("supported treatment tag");
        let mut expected = before;
        expected.proposal.survival_support = Some(expected_tag);
        assert_eq!(events.as_slice(), &[expected]);
        assert_eq!(
            annotate_survival_interaction_qos_treatments(
                &mut events,
                Some(&advice),
                InstallationId(77),
                world(1).identity,
                41,
            ),
            0
        );
    }

    #[test]
    fn survival_annotation_rejects_non_root_terminal_and_invalid_advice() {
        let advice = active_qos_advice(41);
        let mut natural = committed_interaction_treatment();
        natural.key.mode = ExplorationMode::Natural;
        natural.key.arm = ExplorationArm::NaturalObservation;
        natural.key.action_class = ActionClass::Natural;
        natural.arm = ExplorationArm::NaturalObservation;
        natural.treatment = false;

        let mut control = committed_interaction_treatment();
        control.key.mode = ExplorationMode::Control;
        control.treatment = false;

        let mut member = committed_interaction_treatment();
        member.key.action_class = ActionClass::InteractionForeground;

        let mut events = CycleDecisionEvents::default();
        events.extend([
            interaction_treatment_event(
                "interaction_qos:foreground@standard",
                ActuatorDecisionOutcome::Pending,
                natural,
            ),
            interaction_treatment_event(
                "interaction_qos:foreground@standard",
                ActuatorDecisionOutcome::Pending,
                control,
            ),
            interaction_treatment_event(
                "task_qos:foreground",
                ActuatorDecisionOutcome::Pending,
                member,
            ),
            interaction_treatment_event(
                "interaction_qos:foreground@standard",
                ActuatorDecisionOutcome::Reverted,
                committed_interaction_treatment(),
            ),
        ]);
        let before = events.as_slice().to_vec();

        assert_eq!(
            annotate_survival_interaction_qos_treatments(
                &mut events,
                Some(&advice),
                InstallationId(77),
                world(1).identity,
                41,
            ),
            0
        );
        assert_eq!(events.as_slice(), before.as_slice());

        let mut eligible = CycleDecisionEvents::default();
        assert!(eligible.push(interaction_treatment_event(
            "interaction_qos:foreground@standard",
            ActuatorDecisionOutcome::Pending,
            committed_interaction_treatment(),
        )));
        let eligible_before = eligible.as_slice().to_vec();
        let mut wrong_identity = world(1).identity;
        wrong_identity.session_revision = 99;
        assert_eq!(
            annotate_survival_interaction_qos_treatments(
                &mut eligible,
                Some(&advice),
                InstallationId(77),
                wrong_identity,
                41,
            ),
            0
        );
        assert_eq!(eligible.as_slice(), eligible_before.as_slice());
        let expired = SurvivalPrearmAdvice {
            valid_through_cycle: 40,
            ..advice.clone()
        };
        assert_eq!(
            annotate_survival_interaction_qos_treatments(
                &mut eligible,
                Some(&expired),
                InstallationId(77),
                world(1).identity,
                41,
            ),
            0
        );
        assert_eq!(eligible.as_slice(), eligible_before.as_slice());
        let multi_source = SurvivalPrearmAdvice {
            source_episode_id: None,
            ..advice
        };
        assert_eq!(
            annotate_survival_interaction_qos_treatments(
                &mut eligible,
                Some(&multi_source),
                InstallationId(77),
                world(1).identity,
                41,
            ),
            0
        );
        assert_eq!(eligible.as_slice(), eligible_before.as_slice());

        let mut no_action = CycleDecisionEvents::default();
        assert_eq!(
            annotate_survival_interaction_qos_treatments(
                &mut no_action,
                Some(&active_qos_advice(41)),
                InstallationId(77),
                world(1).identity,
                41,
            ),
            0
        );
        assert!(no_action.is_empty());
    }

    #[test]
    fn pair_gold_adapter_ignores_action_key_and_keeps_only_contract_fields() {
        let first = survival_pair_gold_observation(&pair_gold_record("arbitrary:one"), 55);
        let second = survival_pair_gold_observation(&pair_gold_record("forged:two"), 55);
        assert_eq!(first, second);
        assert_eq!(first.pair_id, 81);
        assert_eq!(first.origin_installation_id, 77);
        assert_eq!(first.treatment_decision_id, DecisionId(701));
        assert_eq!(first.observed_cycle, 55);
    }

    #[test]
    fn pending_pair_gold_retries_through_closure_then_discards_unknown_receipt() {
        let snapshot = world(1);
        let next_snapshot = world(2);
        let closed_snapshot = world(3);
        let signal = IncidentSignal::new(IncidentKind::Memory, 0.9, 1.0, 9, 10).unwrap();
        let mut runtime = pair_gold_runtime();
        runtime.tick(SurvivalRuntimeTickInput {
            world: &snapshot,
            cycle: 1,
            monotonic_ms: 10,
            p95_ms: 30.0,
            health: SurvivalHealthSnapshot::default(),
            signals: std::slice::from_ref(&signal),
            sources: SurvivalSourceAvailability::default(),
            permit: None,
        });
        runtime.enqueue_pair_gold_observation(
            snapshot.identity,
            runtime.generation(),
            pair_gold_observation(82),
        );
        runtime.process_pending_pair_gold(&snapshot, 100);
        assert_eq!(runtime.pending_pair_gold.len(), 1);

        runtime.tick(SurvivalRuntimeTickInput {
            world: &next_snapshot,
            cycle: 2,
            monotonic_ms: 11,
            p95_ms: 30.0,
            health: SurvivalHealthSnapshot::default(),
            signals: &[],
            sources: SurvivalSourceAvailability::default(),
            permit: None,
        });
        runtime.tick(SurvivalRuntimeTickInput {
            world: &closed_snapshot,
            cycle: 3,
            monotonic_ms: 11 + apollo_engine::engine::survival_evolution::RECOVERY_MS,
            p95_ms: 30.0,
            health: SurvivalHealthSnapshot::default(),
            signals: &[],
            sources: SurvivalSourceAvailability::default(),
            permit: None,
        });
        assert_eq!(runtime.pending_pair_gold.len(), 1);
        runtime.process_pending_pair_gold(&closed_snapshot, 101);
        assert!(runtime.pending_pair_gold.is_empty());
    }

    #[test]
    fn pair_gold_queue_deduplicates_replays_and_clears_on_identity_generation_boundary() {
        let snapshot = world(1);
        let signal = IncidentSignal::new(IncidentKind::Memory, 0.9, 1.0, 9, 10).unwrap();
        let mut runtime = pair_gold_runtime();
        runtime.tick(SurvivalRuntimeTickInput {
            world: &snapshot,
            cycle: 1,
            monotonic_ms: 10,
            p95_ms: 30.0,
            health: SurvivalHealthSnapshot::default(),
            signals: std::slice::from_ref(&signal),
            sources: SurvivalSourceAvailability::default(),
            permit: None,
        });
        let generation = runtime.generation();
        runtime.enqueue_pair_gold_observation(
            snapshot.identity,
            generation,
            pair_gold_observation(83),
        );
        runtime.enqueue_pair_gold_observation(
            snapshot.identity,
            generation,
            pair_gold_observation(83),
        );
        assert_eq!(runtime.pending_pair_gold.len(), 1);

        let mut changed = snapshot.clone();
        changed.identity.session_revision = changed.identity.session_revision.saturating_add(1);
        runtime.tick(SurvivalRuntimeTickInput {
            world: &changed,
            cycle: 2,
            monotonic_ms: 11,
            p95_ms: 30.0,
            health: SurvivalHealthSnapshot::default(),
            signals: &[],
            sources: SurvivalSourceAvailability::default(),
            permit: None,
        });
        assert!(runtime.generation() > generation);
        assert!(runtime.pending_pair_gold.is_empty());
    }

    #[test]
    fn normalized_signals_remain_numeric_and_media_needs_continuity_incident() {
        let signals = normalize_incident_signals(
            SurvivalSignalInputs {
                memory_active: false,
                real_overflow: false,
                memory_severity: 0.0,
                stutter_active: false,
                stutter_score: 0.0,
                thermal_active: false,
                gpu_throttled: false,
                media_active: true,
                confirmed_zombies: 0,
                sources: SurvivalSourceAvailability {
                    media: true,
                    ..SurvivalSourceAvailability::default()
                },
            },
            777,
        );
        assert!(signals.is_empty());

        let signals = normalize_incident_signals(
            SurvivalSignalInputs {
                stutter_active: true,
                stutter_score: 0.8,
                media_active: true,
                sources: SurvivalSourceAvailability {
                    stutter: true,
                    media: true,
                    ..SurvivalSourceAvailability::default()
                },
                ..SurvivalSignalInputs::default()
            },
            777,
        );
        assert!(signals
            .iter()
            .any(|signal| signal.kind == IncidentKind::Stutter));
        assert!(signals
            .iter()
            .any(|signal| signal.kind == IncidentKind::Media));
        assert!(signals.iter().all(|signal| signal.observed_mono_ms == 777));
        let json = serde_json::to_string(&signals)
            .unwrap()
            .to_ascii_lowercase();
        for forbidden in ["pid", "name", "target", "title", "path", "url", "content"] {
            assert!(!json.contains(forbidden));
        }
    }

    #[test]
    fn shadow_runtime_does_not_submit_or_complete_without_a_real_permit() {
        let mut runtime = SurvivalEvolutionRuntime::new();
        let snapshot = world(1);
        let first = runtime.tick(SurvivalRuntimeTickInput {
            world: &snapshot,
            cycle: 1,
            monotonic_ms: 0,
            p95_ms: 30.0,
            health: SurvivalHealthSnapshot::default(),
            signals: &[],
            sources: SurvivalSourceAvailability::default(),
            permit: None,
        });
        assert!(first.completions.is_empty());
        assert_eq!(first.submitted_total, 0);
        assert_eq!(first.status.lifecycle, SurvivalLifecycle::Idle);
    }

    #[test]
    fn worker_completion_duration_is_relative_to_submission() {
        assert_eq!(elapsed_since_submission_us(4_000, 4_000), 0);
        assert_eq!(elapsed_since_submission_us(4_000, 4_025), 25_000);
        assert_eq!(elapsed_since_submission_us(4_025, 4_000), 0);
    }

    fn simulation_test_permit(generation: u64, budget_us: u64) -> JobPermit {
        JobPermit {
            job: JobId::SurvivalSimulation,
            snapshot_id: SnapshotId::new(9, 11),
            workload_id: 11,
            capability_revision: 3,
            thermal_power_revision: 5,
            process_identity_revision: 7,
            generation: 1,
            model_revision: generation,
            submitted_mono_us: 100_000,
            deadline_mono_us: 100_000 + budget_us,
            predicted_us: budget_us,
            value_q: 1,
            score_q: 1,
            dependencies: &[],
            should_execute: true,
        }
    }

    #[test]
    fn survival_simulation_deadline_cannot_exceed_exact_scheduler_grant() {
        let snapshot = world(11);
        let permit = simulation_test_permit(7, 6_000);
        assert_eq!(
            simulation_deadline_for_permit(&permit, &snapshot, 7, 4000, 6_000),
            Some(4006),
            "6ms budget never becomes the former 1000ms internal deadline"
        );
        assert_eq!(
            simulation_deadline_for_permit(
                &simulation_test_permit(7, 5_999),
                &snapshot,
                7,
                4000,
                5_999
            ),
            Some(4005),
            "fractional milliseconds must round DOWN"
        );
        assert_eq!(
            simulation_deadline_for_permit(
                &simulation_test_permit(7, 999),
                &snapshot,
                7,
                4000,
                999
            ),
            None,
            "insufficient interval cannot silently mint a full millisecond"
        );
        let mut denied = permit.clone();
        denied.should_execute = false;
        assert_eq!(
            simulation_deadline_for_permit(&denied, &snapshot, 7, 4000, 6_000),
            None
        );
        denied = permit.clone();
        denied.model_revision = 8;
        assert_eq!(
            simulation_deadline_for_permit(&denied, &snapshot, 7, 4000, 6_000),
            None
        );
        denied = permit.clone();
        denied.workload_id = 100;
        assert_eq!(
            simulation_deadline_for_permit(&denied, &snapshot, 7, 4000, 6_000),
            None
        );
        denied = permit.clone();
        denied.job = JobId::HardwarePrediction;
        assert_eq!(
            simulation_deadline_for_permit(&denied, &snapshot, 7, 4000, 6_000),
            None
        );
        // Same epoch, model and budget still cannot make an older scheduler
        // world snapshot executable in a newer cycle or under new thermal/PID
        // identity. The worker must not run merely to receive a stale ACK.
        for break_scope in 0..=5 {
            denied = permit.clone();
            match break_scope {
                0 => denied.snapshot_id = SnapshotId::new(9, 10),
                1 => denied.thermal_power_revision += 1,
                2 => denied.process_identity_revision += 1,
                3 => denied.capability_revision += 1,
                4 => denied.snapshot_id = SnapshotId::new(10, 11),
                _ => denied.generation = 0,
            }
            assert_eq!(
                simulation_deadline_for_permit(&denied, &snapshot, 7, 4000, 6_000),
                None,
                "incompatible permit scope {break_scope} must never dispatch"
            );
        }
        let mut killed = snapshot.clone();
        killed.identity.kill_switch = true;
        assert_eq!(
            simulation_deadline_for_permit(&permit, &killed, 7, 4000, 6_000),
            None
        );
        assert_eq!(
            simulation_deadline_for_permit(&permit, &snapshot, 7, 4000, 1_900),
            Some(4001),
            "late grant can spend only its remaining whole millisecond"
        );
        assert_eq!(
            simulation_deadline_for_permit(&permit, &snapshot, 7, 4000, 0),
            None,
            "a physically expired permit cannot reissue a fresh window"
        );
    }

    #[test]
    fn survival_worker_queue_time_is_part_of_real_completion_deadline() {
        let now = Instant::now();
        let enqueued_at = now - Duration::from_millis(50);
        // A 2ms job waiting 50ms in the queue is 52ms old, not a
        // retrospectively successful 2ms submission under a 6ms grant.
        let finished_at = now + Duration::from_millis(2);
        let actual = completion_from_capture(4_000, enqueued_at, finished_at);
        assert!(actual >= 4_052);
        assert!(actual > 4_006);
        // Future/inconsistent physical clocks never become successful.
        assert_eq!(completion_from_capture(4_000, now, enqueued_at), u64::MAX);
    }

    #[test]
    fn cancelled_stale_worker_result_cannot_block_newer_exact_completion() {
        let mailbox = Mutex::new(None);
        let key = SurvivalJobKey {
            episode_id: 5,
            generation: 9,
            deadline_mono_ms: 2_000,
            advice_digest: 77,
        };
        let reply = |execution_id| WorkerResult {
            execution_id,
            key,
            completed_mono_ms: 1_006,
            completed_at: Instant::now(),
            elapsed_us: 200,
            result: None,
        };
        // A was cancelled but its worker reply occupied the old capacity-one
        // result channel. B must replace it, never be silently discarded.
        publish_worker_result(&mailbox, reply(1));
        publish_worker_result(&mailbox, reply(2));
        // A late/stale publisher is not allowed to overwrite B either.
        publish_worker_result(&mailbox, reply(1));
        assert_eq!(mailbox.lock_recover().take().unwrap().execution_id, 2);
        assert!(mailbox.lock_recover().is_none());
        // Neither publishing nor taking a reply is scheduler acceptance.
    }

    #[test]
    fn survival_prequeue_delay_is_never_backdated_to_worker_enqueue() {
        // T is original incident acquisition, the grant arrives at T+20ms,
        // and the queue/worker finishes at T+22ms. The model must not
        // pretend the result physically completed at T+2ms.
        let done = Instant::now();
        let captured_at = done - Duration::from_millis(22);
        let enqueued_at = done - Duration::from_millis(2);
        let real_completion = completion_from_capture(1_000, captured_at, done);
        let invalid_reanchor = completion_from_capture(1_000, enqueued_at, done);
        assert!(real_completion >= 1_022);
        assert!(real_completion > 1_006);
        assert_eq!(invalid_reanchor, 1_002);
        let immediate =
            completion_from_capture(1_000, enqueued_at, enqueued_at + Duration::from_millis(2));
        assert_eq!(immediate, 1_002);
    }

    #[test]
    fn lost_worker_receipt_expires_permit_and_clears_inflight_status() {
        let mut runtime = SurvivalEvolutionRuntime::new();
        let snapshot = world(1);
        // Exercise bounded recovery when the result channel stays Empty:
        // an absent worker receipt can never hold this optional slot forever.
        runtime.in_flight_permit = Some(InFlightPermit {
            permit: simulation_test_permit(runtime.engine.generation(), 6_000),
            grant: WorkerExecutionGrant {
                execution_id: 1,
                deadline_at: Instant::now() - Duration::from_millis(1),
                cancelled: Arc::new(AtomicBool::new(false)),
            },
            submitted_mono_ms: 100,
            deadline_mono_ms: 106,
            // A timeout merely discards this opaque key; no result carrying
            // these values could be admitted as a real simulation.
            key: SurvivalJobKey {
                episode_id: 0,
                generation: 0,
                deadline_mono_ms: 0,
                advice_digest: 0,
            },
        });
        let output = runtime.tick(SurvivalRuntimeTickInput {
            world: &snapshot,
            cycle: 1,
            monotonic_ms: 107,
            p95_ms: 30.0,
            health: SurvivalHealthSnapshot::default(),
            signals: &[],
            sources: SurvivalSourceAvailability::default(),
            permit: None,
        });
        assert!(runtime.in_flight_permit.is_none());
        assert_eq!(output.completions.len(), 1);
        assert_eq!(output.completions[0].status, JobCompletionStatus::Cancelled);
        assert_eq!(output.stale_total, 1);
    }

    #[test]
    fn rejected_scheduler_ack_never_commits_survival_strategy_or_spends_foreign_permit() {
        let mut runtime = SurvivalEvolutionRuntime::new();
        let recovery = apollo_engine::engine::survival_evolution::RECOVERY_MS;
        let signal = IncidentSignal::new(IncidentKind::Memory, 0.9, 1.0, 9, 10).unwrap();
        for (cycle, monotonic_ms, active) in
            [(1, 10, true), (2, 11, false), (3, 11 + recovery, false)]
        {
            let snapshot = world(cycle);
            let signals = if active {
                std::slice::from_ref(&signal)
            } else {
                &[]
            };
            runtime.tick(SurvivalRuntimeTickInput {
                world: &snapshot,
                cycle,
                monotonic_ms,
                p95_ms: 30.0,
                health: SurvivalHealthSnapshot::default(),
                signals,
                sources: SurvivalSourceAvailability::default(),
                permit: None,
            });
        }
        let snapshot = world(3);
        let captured_mono_ms = 11 + recovery;
        let generation = runtime.engine.generation();
        let request = runtime
            .engine
            .take_simulation_request(
                &snapshot,
                captured_mono_ms,
                captured_mono_ms + 6,
                &simulation_candidates(),
            )
            .expect("real closed episode is pending");
        let result = VerifiedSurvivalSimulation::run(request);
        let permit = simulation_test_permit(generation, 6_000);
        runtime.awaiting_scheduler_ack = Some(AwaitingSimulationAck {
            permit: permit.clone(),
            available_source_mask: result.result().available_source_mask,
            consumed_source_mask: result.result().consumed_source_mask,
            decisive_source_mask: result.result().decisive_source_mask,
            result,
        });
        let mut wrong_permit = permit.clone();
        wrong_permit.generation += 1;
        assert!(!runtime.finalize_scheduler_ack(
            &wrong_permit,
            CompletionDisposition::Accepted,
            Some(&snapshot),
            captured_mono_ms + 1,
        ));
        assert!(runtime.awaiting_scheduler_ack.is_some());
        assert!(runtime.engine.has_in_flight_simulation());
        assert!(!runtime.finalize_scheduler_ack(
            &permit,
            CompletionDisposition::Stale,
            Some(&snapshot),
            captured_mono_ms + 1,
        ));
        assert!(runtime.awaiting_scheduler_ack.is_none());
        assert!(!runtime.engine.has_in_flight_simulation());
        assert!(runtime.engine.pending_simulation_episode_id().is_some());
        assert!(runtime.engine.strategies().is_empty());
    }

    fn pending_closed_survival_request(
        runtime: &mut SurvivalEvolutionRuntime,
    ) -> (WorldStateSnapshot, SurvivalSimulationRequest) {
        let recovery = apollo_engine::engine::survival_evolution::RECOVERY_MS;
        let signal = IncidentSignal::new(IncidentKind::Memory, 0.9, 1.0, 9, 10).unwrap();
        for (cycle, mono, active) in [(1, 10, true), (2, 11, false), (3, 11 + recovery, false)] {
            runtime.tick(SurvivalRuntimeTickInput {
                world: &world(cycle),
                cycle,
                monotonic_ms: mono,
                p95_ms: 30.0,
                health: SurvivalHealthSnapshot::default(),
                signals: if active {
                    std::slice::from_ref(&signal)
                } else {
                    &[]
                },
                sources: SurvivalSourceAvailability::default(),
                permit: None,
            });
        }
        let snapshot = world(3);
        let request = runtime
            .engine
            .take_simulation_request(
                &snapshot,
                11 + recovery,
                17 + recovery,
                &simulation_candidates(),
            )
            .expect("closed episode is eligible for a later real grant");
        (snapshot, request)
    }

    #[test]
    fn expired_or_revoked_worker_grant_never_starts_queued_oracle() {
        let mut runtime = SurvivalEvolutionRuntime::new();
        let (_snapshot, request) = pending_closed_survival_request(&mut runtime);
        let key = SurvivalJobKey::for_request(&request);
        let expired = WorkerExecutionGrant {
            execution_id: 42,
            deadline_at: Instant::now() - Duration::from_millis(10),
            cancelled: Arc::new(AtomicBool::new(false)),
        };
        runtime
            .worker_tx
            .as_ref()
            .unwrap()
            .try_send(WorkerCommand::Simulate {
                request: Box::new(request.clone()),
                captured_at: Instant::now() - Duration::from_millis(50),
                grant: expired,
            })
            .unwrap();
        let started = Instant::now();
        let rejected = loop {
            if let Some(reply) = runtime.result_mailbox.lock_recover().take() {
                break reply;
            }
            assert!(started.elapsed() < Duration::from_secs(1));
            thread::sleep(Duration::from_millis(1));
        };
        assert_eq!(rejected.key, key);
        assert_eq!(rejected.execution_id, 42);
        assert!(rejected.result.is_none(), "expired queue work must not run");

        let mut checks = 0;
        assert!(
            VerifiedSurvivalSimulation::run_guarded(request, || {
                checks += 1;
                checks < 3
            })
            .is_none(),
            "revocation during the bounded search discards the entire answer"
        );
        assert!(checks >= 3);
        assert!(runtime.engine.strategies().is_empty());
    }

    #[test]
    fn new_incident_discards_completed_survival_result_before_scheduler_ack() {
        let mut runtime = SurvivalEvolutionRuntime::new();
        let (_snapshot, request) = pending_closed_survival_request(&mut runtime);
        let permit = simulation_test_permit(runtime.engine.generation(), 6_000);
        let result = VerifiedSurvivalSimulation::run(request);
        runtime.awaiting_scheduler_ack = Some(AwaitingSimulationAck {
            permit: permit.clone(),
            available_source_mask: result.result().available_source_mask,
            consumed_source_mask: result.result().consumed_source_mask,
            decisive_source_mask: result.result().decisive_source_mask,
            result,
        });
        let signal = IncidentSignal::new(IncidentKind::Memory, 0.95, 1.0, 9, 100).unwrap();
        let next = world(4);
        runtime.tick(SurvivalRuntimeTickInput {
            world: &next,
            cycle: 4,
            monotonic_ms: 12 + apollo_engine::engine::survival_evolution::RECOVERY_MS,
            p95_ms: 30.0,
            health: SurvivalHealthSnapshot::default(),
            signals: &[signal],
            sources: SurvivalSourceAvailability::default(),
            permit: None,
        });
        assert_eq!(runtime.engine.status().lifecycle, SurvivalLifecycle::Active);
        assert!(runtime.awaiting_scheduler_ack.is_none());
        assert!(!runtime.finalize_scheduler_ack(
            &permit,
            CompletionDisposition::Accepted,
            Some(&next),
            12 + apollo_engine::engine::survival_evolution::RECOVERY_MS,
        ));
        assert!(runtime.engine.strategies().is_empty());
        assert!(!runtime.engine.has_in_flight_simulation());
        assert!(runtime.engine.pending_simulation_episode_id().is_some());
    }

    #[test]
    fn foreign_epoch_and_duplicate_ack_never_admit_a_survival_result() {
        let mut runtime = SurvivalEvolutionRuntime::new();
        let (snapshot, request) = pending_closed_survival_request(&mut runtime);
        let permit = simulation_test_permit(runtime.engine.generation(), 6_000);
        let result = VerifiedSurvivalSimulation::run(request);
        runtime.awaiting_scheduler_ack = Some(AwaitingSimulationAck {
            permit: permit.clone(),
            available_source_mask: result.result().available_source_mask,
            consumed_source_mask: result.result().consumed_source_mask,
            decisive_source_mask: result.result().decisive_source_mask,
            result,
        });
        let mut foreign = snapshot.clone();
        foreign.identity.daemon_epoch += 1;
        assert!(!runtime.finalize_scheduler_ack(
            &permit,
            CompletionDisposition::Accepted,
            Some(&foreign),
            15,
        ));
        assert!(!runtime.finalize_scheduler_ack(
            &permit,
            CompletionDisposition::Accepted,
            Some(&snapshot),
            15,
        ));
        assert!(runtime.engine.strategies().is_empty());
        assert!(runtime.engine.pending_simulation_episode_id().is_some());
    }

    #[test]
    fn fresh_optional_grant_is_cancelled_before_worker_on_current_health_regression() {
        let mut runtime = SurvivalEvolutionRuntime::new();
        let (_closed, _request) = pending_closed_survival_request(&mut runtime);
        runtime.engine.cancel_in_flight_simulation();
        let mut permit = simulation_test_permit(runtime.engine.generation(), 6_000);
        permit.snapshot_id = SnapshotId::new(9, 4);
        let now_ms = 12 + apollo_engine::engine::survival_evolution::RECOVERY_MS;
        let output = runtime.tick_with_scheduler_deadline(
            SurvivalRuntimeTickInput {
                world: &world(4),
                cycle: 4,
                monotonic_ms: now_ms,
                p95_ms: 30.0,
                health: SurvivalHealthSnapshot {
                    failures_total: 1,
                    ..SurvivalHealthSnapshot::default()
                },
                signals: &[],
                sources: SurvivalSourceAvailability::default(),
                permit: Some(permit.clone()),
            },
            Some(Instant::now() + Duration::from_millis(200)),
        );
        assert_eq!(output.status.blocker, SurvivalBlocker::HealthRegression);
        assert_eq!(output.submitted_total, 0, "no optional CPU work dispatched");
        assert_eq!(output.completions.len(), 1);
        assert_eq!(output.completions[0].permit, permit);
        assert_eq!(output.completions[0].status, JobCompletionStatus::Cancelled);
        assert!(runtime.in_flight_permit.is_none());
        assert!(runtime.engine.pending_simulation_episode_id().is_some());
        assert!(runtime.engine.strategies().is_empty());

        // A later safe tick does not inherit the old health regression and
        // may legitimately request a NEW, separately issued physical grant.
        let mut retry_permit = simulation_test_permit(runtime.engine.generation(), 6_000);
        retry_permit.snapshot_id = SnapshotId::new(9, 5);
        let retry = runtime.tick_with_scheduler_deadline(
            SurvivalRuntimeTickInput {
                world: &world(5),
                cycle: 5,
                monotonic_ms: now_ms + 1,
                p95_ms: 30.0,
                health: SurvivalHealthSnapshot {
                    failures_total: 1,
                    ..SurvivalHealthSnapshot::default()
                },
                signals: &[],
                sources: SurvivalSourceAvailability::default(),
                permit: Some(retry_permit),
            },
            Some(Instant::now() + Duration::from_millis(200)),
        );
        assert_eq!(retry.submitted_total, 1, "new valid grant may retry safely");
        assert!(
            runtime.engine.strategies().is_empty(),
            "a submitted worker is not an accepted strategy or forged ACK"
        );
    }

    #[test]
    fn current_health_regression_revokes_prior_worker_grant_and_retains_scar() {
        let mut runtime = SurvivalEvolutionRuntime::new();
        let (_closed, request) = pending_closed_survival_request(&mut runtime);
        let permit = simulation_test_permit(runtime.engine.generation(), 6_000);
        let token = WorkerExecutionGrant {
            execution_id: 17,
            deadline_at: Instant::now() + Duration::from_secs(1),
            cancelled: Arc::new(AtomicBool::new(false)),
        };
        let submitted = 11 + apollo_engine::engine::survival_evolution::RECOVERY_MS;
        runtime.in_flight_permit = Some(InFlightPermit {
            permit: permit.clone(),
            grant: token.clone(),
            key: SurvivalJobKey::for_request(&request),
            submitted_mono_ms: submitted,
            deadline_mono_ms: submitted + 6,
        });
        let output = runtime.tick(SurvivalRuntimeTickInput {
            world: &world(4),
            cycle: 4,
            monotonic_ms: submitted + 1,
            p95_ms: 30.0,
            health: SurvivalHealthSnapshot {
                rollback_failures_total: 1,
                ..SurvivalHealthSnapshot::default()
            },
            signals: &[],
            sources: SurvivalSourceAvailability::default(),
            permit: None,
        });
        assert!(token.cancelled.load(Ordering::Acquire));
        assert!(runtime.in_flight_permit.is_none());
        assert_eq!(output.completions.len(), 1);
        assert_eq!(output.completions[0].permit, permit);
        assert_eq!(output.completions[0].status, JobCompletionStatus::Cancelled);
        assert!(runtime.engine.pending_simulation_episode_id().is_some());
        assert!(!runtime.finalize_scheduler_ack(
            &permit,
            CompletionDisposition::Accepted,
            Some(&world(4)),
            submitted + 1,
        ));
    }

    #[test]
    fn prearm_advice_filters_steps_by_lifecycle_without_targeting_processes() {
        let identity = world(1).identity;
        let intent = apollo_engine::engine::survival_evolution::SurvivalStrategyIntent {
            strategy_id: 7,
            generation: 3,
            identity,
            context_match_q: 9_000,
            source_episode_id: Some(11),
            recurrence_episode_id: 13,
            strategy_uncertainty_q: 1_000,
            permitted_steps: vec![
                StrategyStep::new(
                    SafeActionClass::CancelOptionalCompute,
                    StrategyTiming::Immediate,
                    8_000,
                    1_000,
                ),
                StrategyStep::new(
                    SafeActionClass::InteractionQos,
                    StrategyTiming::Onset,
                    5_000,
                    1_000,
                ),
                StrategyStep::new(
                    SafeActionClass::TemporalBoost,
                    StrategyTiming::Recovery,
                    4_000,
                    1_000,
                ),
            ],
            bronze_advisory: true,
        };

        let active = SurvivalPrearmAdvice::from_intent(&intent, SurvivalLifecycle::Active, 41)
            .expect("active advice");
        assert!(active.cancel_optional);
        assert!(active.interaction_qos_support);
        assert!(!active.temporal_boost_support);
        assert_eq!(active.valid_through_cycle, 42);
        let tag = active
            .support_tag_for(InstallationId(77), SafeActionClass::InteractionQos)
            .expect("single-source support tag");
        assert_eq!(tag.source_episode_id, 11);
        assert_eq!(tag.recurrence_episode_id, 13);
        assert_eq!(tag.strategy_uncertainty_q, 1_000);
        let multi_source = SurvivalPrearmAdvice {
            source_episode_id: None,
            ..active.clone()
        };
        assert!(multi_source
            .support_tag_for(InstallationId(77), SafeActionClass::InteractionQos)
            .is_none());

        let recovery =
            SurvivalPrearmAdvice::from_intent(&intent, SurvivalLifecycle::Recovering, 42)
                .expect("recovery advice");
        assert!(!recovery.cancel_optional);
        assert!(!recovery.interaction_qos_support);
        assert!(recovery.temporal_boost_support);
    }

    #[test]
    fn runtime_observation_uses_the_daemon_cycle_coordinate() {
        let mut runtime = SurvivalEvolutionRuntime::new();
        let snapshot = world(1);
        let signal = IncidentSignal::new(IncidentKind::Memory, 0.9, 1.0, 9, 10).unwrap();
        runtime.tick(SurvivalRuntimeTickInput {
            world: &snapshot,
            cycle: 73,
            monotonic_ms: 10,
            p95_ms: 30.0,
            health: SurvivalHealthSnapshot::default(),
            signals: &[signal],
            sources: SurvivalSourceAvailability::default(),
            permit: None,
        });

        let episode = runtime.engine.active_episode().unwrap();
        assert_eq!(episode.incident_started_cycle, 73);
        assert_eq!(episode.last_observed_cycle, 73);
        assert_eq!(episode.frames.last().unwrap().capture_cycle, 73);
    }

    #[test]
    fn runtime_health_regression_preserves_the_incident_as_non_authoritative() {
        let mut runtime = SurvivalEvolutionRuntime::new();
        let snapshot = world(1);
        let signal = IncidentSignal::new(IncidentKind::Memory, 0.9, 1.0, 9, 10).unwrap();
        runtime.tick(SurvivalRuntimeTickInput {
            world: &snapshot,
            cycle: 1,
            monotonic_ms: 10,
            p95_ms: 30.0,
            health: SurvivalHealthSnapshot::default(),
            signals: std::slice::from_ref(&signal),
            sources: SurvivalSourceAvailability::default(),
            permit: None,
        });
        let output = runtime.tick(SurvivalRuntimeTickInput {
            world: &snapshot,
            cycle: 2,
            monotonic_ms: 11,
            p95_ms: 30.0,
            health: SurvivalHealthSnapshot {
                decision_event_drops_total: 1,
                ..SurvivalHealthSnapshot::default()
            },
            signals: std::slice::from_ref(&signal),
            sources: SurvivalSourceAvailability::default(),
            permit: None,
        });

        assert_eq!(output.status.blocker, SurvivalBlocker::HealthRegression);
        assert!(!runtime.engine.active_episode().unwrap().authority_eligible);
    }

    #[test]
    fn model_advice_builder_maps_exact_inputs_without_inventing_causal_evidence() {
        let template = SurvivalModelAdvice {
            identity: world(1).identity,
            generation: 3,
            episode_id: 5,
            captured_cycle: 9,
            captured_mono_ms: 11,
            peak_severity_q: 8_000,
            ..Default::default()
        };
        let advice = build_survival_model_advice(
            template,
            SurvivalModelInputs {
                interaction_qos_world: SurvivalWorldEvidence {
                    available: true,
                    utility: 0.72,
                    quality: 0.91,
                    exact: true,
                    veto: false,
                },
                interaction_qos_gpu: SurvivalGpuEvidence {
                    available: true,
                    rank_support: 0.004,
                },
                nars_available: true,
                nars_drift: 0.40,
                ..SurvivalModelInputs::default()
            },
        );

        let qos = advice.action(SafeActionClass::InteractionQos);
        assert!(advice.available_source_mask & SURVIVAL_MODEL_SOURCE_WORLD != 0);
        assert!(advice.available_source_mask & SURVIVAL_MODEL_SOURCE_GPU != 0);
        assert!(advice.available_source_mask & SURVIVAL_MODEL_SOURCE_NARS != 0);
        assert_eq!(
            advice.available_source_mask & SURVIVAL_MODEL_SOURCE_CAUSAL,
            0
        );
        assert!(qos.world_exact);
        assert!(!qos.world_veto);
        assert!(qos.world_utility_q > 0);
        assert!(qos.world_quality_q >= 9_000);
        assert_eq!(qos.gpu_tiebreak_q, 1);
    }

    #[test]
    fn model_advice_builder_keeps_missing_evidence_neutral() {
        let template = SurvivalModelAdvice {
            identity: world(1).identity,
            generation: 3,
            episode_id: 5,
            ..Default::default()
        };
        let advice = build_survival_model_advice(template, SurvivalModelInputs::default());

        assert_eq!(advice.available_source_mask, 0);
        assert_eq!(advice.global_nars_drift_q, 0);
        assert!(advice
            .actions
            .iter()
            .all(|action| *action == Default::default()));
    }

    #[test]
    fn model_advice_builder_distinguishes_missing_nars_from_valid_zero_drift() {
        let template = SurvivalModelAdvice::default();
        let missing = build_survival_model_advice(
            template.clone(),
            SurvivalModelInputs {
                nars_available: false,
                nars_drift: 0.0,
                ..SurvivalModelInputs::default()
            },
        );
        assert_eq!(
            missing.available_source_mask & SURVIVAL_MODEL_SOURCE_NARS,
            0
        );

        let zero_drift = build_survival_model_advice(
            template,
            SurvivalModelInputs {
                nars_available: true,
                nars_drift: 0.0,
                ..SurvivalModelInputs::default()
            },
        );
        assert_ne!(
            zero_drift.available_source_mask & SURVIVAL_MODEL_SOURCE_NARS,
            0
        );
        assert_eq!(zero_drift.global_nars_drift_q, 0);
    }

    #[test]
    fn model_advice_builder_maps_only_the_explicit_mpc_safe_catalog() {
        let template = SurvivalModelAdvice::default();
        let tighten = build_survival_model_advice(
            template.clone(),
            SurvivalModelInputs {
                mpc_recommendation: 1,
                mpc_urgency: 0.5,
                ..SurvivalModelInputs::default()
            },
        );
        assert!(tighten.available_source_mask & SURVIVAL_MODEL_SOURCE_MPC != 0);
        assert_eq!(
            tighten
                .action(SafeActionClass::ReduceSpeculation)
                .mpc_compatibility_q,
            1
        );
        assert_eq!(
            tighten
                .action(SafeActionClass::TuneBudget)
                .mpc_compatibility_q,
            1
        );
        assert_eq!(
            tighten
                .action(SafeActionClass::InteractionQos)
                .mpc_compatibility_q,
            0
        );

        let aggressive = build_survival_model_advice(
            template.clone(),
            SurvivalModelInputs {
                mpc_recommendation: 2,
                mpc_urgency: 0.5,
                ..SurvivalModelInputs::default()
            },
        );
        assert_eq!(
            aggressive
                .action(SafeActionClass::InteractionQos)
                .mpc_compatibility_q,
            1
        );
        assert_eq!(
            aggressive
                .action(SafeActionClass::TemporalBoost)
                .mpc_compatibility_q,
            1
        );
        assert_eq!(
            aggressive
                .action(SafeActionClass::TuneBudget)
                .mpc_compatibility_q,
            0
        );

        for recommendation in [0, 3, 4] {
            let neutral = build_survival_model_advice(
                template.clone(),
                SurvivalModelInputs {
                    mpc_recommendation: recommendation,
                    mpc_urgency: 0.9,
                    ..SurvivalModelInputs::default()
                },
            );
            assert_eq!(neutral.available_source_mask & SURVIVAL_MODEL_SOURCE_MPC, 0);
        }
    }

    #[test]
    fn active_runtime_template_rejects_stale_identity_without_attaching_advice() {
        let mut runtime = SurvivalEvolutionRuntime::new();
        let snapshot = world(1);
        let signal = IncidentSignal::new(IncidentKind::Memory, 0.9, 1.0, 9, 10).unwrap();
        runtime.tick(SurvivalRuntimeTickInput {
            world: &snapshot,
            cycle: 7,
            monotonic_ms: 10,
            p95_ms: 30.0,
            health: SurvivalHealthSnapshot::default(),
            signals: &[signal],
            sources: SurvivalSourceAvailability::default(),
            permit: None,
        });
        let mut template = runtime
            .model_advice_template(&snapshot, 7, 10)
            .expect("active exact template");
        template.identity.revision += 1;
        assert!(!runtime.attach_model_advice(template));
        let status = runtime.model_advice_status();
        assert_eq!(status.attached_total, 0);
        assert_eq!(status.rejected_total, 1);
    }

    #[test]
    fn numeric_model_advice_never_serializes_process_or_content_data() {
        let template = SurvivalModelAdvice {
            identity: world(1).identity,
            generation: 3,
            episode_id: 5,
            ..Default::default()
        };
        let advice = build_survival_model_advice(
            template,
            SurvivalModelInputs {
                markov: crate::daemon_markov_tick::MarkovSurvivalEvidence::from_prediction_window(
                    true, 0.8, 0.7, true, true, true,
                ),
                ..SurvivalModelInputs::default()
            },
        );
        assert!(advice.available_source_mask & SURVIVAL_MODEL_SOURCE_MARKOV != 0);
        let json = serde_json::to_string(&advice).unwrap().to_ascii_lowercase();
        for forbidden in ["pid", "name", "target", "title", "path", "url", "content"] {
            assert!(!json.contains(forbidden));
        }
    }

    #[test]
    fn resolved_decision_projection_uses_receipts_or_terminal_envelope_not_settled() {
        let receipt_cases = [
            (ExecutionDisposition::Applied, DecisionDisposition::Applied),
            (ExecutionDisposition::Blocked, DecisionDisposition::Blocked),
            (ExecutionDisposition::Failed, DecisionDisposition::Failed),
            (ExecutionDisposition::NoOp, DecisionDisposition::NoOp),
            (
                ExecutionDisposition::Reverted,
                DecisionDisposition::Reverted,
            ),
        ];
        for (receipt_disposition, expected) in receipt_cases {
            let projected = project_resolved_decision(&resolved_episode(
                DecisionLifecycle::Failed,
                Some(ExecutionReceipt {
                    disposition: receipt_disposition,
                    observed_cycle: 17,
                    ..ExecutionReceipt::default()
                }),
            ))
            .unwrap();
            assert_eq!(projected.disposition, expected);
            assert_eq!(projected.proposed_cycle, 11);
            assert_eq!(projected.observed_cycle, 17);
        }

        let terminal_cases = [
            DecisionLifecycle::Applied,
            DecisionLifecycle::Blocked,
            DecisionLifecycle::Failed,
            DecisionLifecycle::NoOp,
            DecisionLifecycle::Reverted,
            DecisionLifecycle::Rejected,
            DecisionLifecycle::Vetoed,
            DecisionLifecycle::Expired,
        ];
        for lifecycle in terminal_cases {
            let projected = project_resolved_decision(&resolved_episode(lifecycle, None)).unwrap();
            assert_eq!(
                projected.disposition,
                terminal_decision_disposition(lifecycle).unwrap()
            );
            assert_eq!(projected.observed_cycle, 19);
        }
        assert!(
            project_resolved_decision(&resolved_episode(DecisionLifecycle::Settled, None))
                .is_none()
        );
        assert!(
            project_resolved_decision(&resolved_episode(DecisionLifecycle::Proposed, None))
                .is_none()
        );
    }

    #[test]
    fn reverted_projection_never_creates_unverified_effect_level_authority() {
        let mut local_clean = resolved_episode(
            DecisionLifecycle::Failed,
            Some(ExecutionReceipt {
                disposition: ExecutionDisposition::Reverted,
                observed_cycle: 17,
                attribution: Some(ReceiptAttribution::local("actuation-broker")),
                ..ExecutionReceipt::default()
            }),
        );
        local_clean.envelope.exploration = Some(committed_interaction_treatment());
        assert!(
            !project_resolved_decision(&local_clean)
                .unwrap()
                .authority_eligible
        );

        // Even the stronger-looking combination of a nonzero local receipt,
        // committed treatment, and a claimed parent is not proof of all
        // required effect-level rollbacks or broker ACKs. Preserve the
        // distinct terminal Reverted for audit but forbid Survival credit.
        let mut apparently_restored = local_clean.clone();
        apparently_restored.envelope.lifecycle = DecisionLifecycle::Reverted;
        apparently_restored
            .envelope
            .receipt
            .as_mut()
            .unwrap()
            .receipt_id = 431;
        apparently_restored.envelope.hierarchy.parent = Some(DecisionId(42));
        let projected = project_resolved_decision(&apparently_restored).unwrap();
        assert_eq!(projected.disposition, DecisionDisposition::Reverted);
        assert!(!projected.authority_eligible);

        let mut imported = local_clean.clone();
        imported.envelope.receipt.as_mut().unwrap().attribution =
            Some(ReceiptAttribution::Imported);
        assert!(
            !project_resolved_decision(&imported)
                .unwrap()
                .authority_eligible
        );

        let mut unattributed = local_clean.clone();
        unattributed.envelope.receipt.as_mut().unwrap().attribution = None;
        assert!(
            !project_resolved_decision(&unattributed)
                .unwrap()
                .authority_eligible
        );

        let mut not_clean = local_clean;
        not_clean.envelope.exploration.as_mut().unwrap().committed = false;
        assert!(
            !project_resolved_decision(&not_clean)
                .unwrap()
                .authority_eligible
        );
    }

    #[test]
    fn non_applied_non_reverted_projections_are_never_authoritative() {
        for disposition in [
            ExecutionDisposition::Blocked,
            ExecutionDisposition::Failed,
            ExecutionDisposition::NoOp,
        ] {
            let projected = project_resolved_decision(&resolved_episode(
                DecisionLifecycle::Failed,
                Some(ExecutionReceipt {
                    disposition,
                    observed_cycle: 17,
                    attribution: Some(ReceiptAttribution::local("actuation-broker")),
                    ..ExecutionReceipt::default()
                }),
            ))
            .unwrap();
            assert!(!projected.authority_eligible);
        }
    }

    #[test]
    fn applied_projection_follows_ledger_authority_eligibility() {
        let receipt = ExecutionReceipt {
            receipt_id: 491,
            disposition: ExecutionDisposition::Applied,
            observed_cycle: 17,
            attribution: Some(ReceiptAttribution::local("actuation-broker")),
            ..ExecutionReceipt::default()
        };
        let authoritative = resolved_episode(DecisionLifecycle::Applied, Some(receipt.clone()));
        assert!(
            project_resolved_decision(&authoritative)
                .unwrap()
                .authority_eligible
        );

        let mut descriptive = resolved_episode(DecisionLifecycle::Applied, Some(receipt));
        descriptive.authority_eligible = false;
        assert!(
            !project_resolved_decision(&descriptive)
                .unwrap()
                .authority_eligible
        );
    }

    #[test]
    fn survival_projection_revalidates_local_applied_after_conflicting_checkpoint_or_replay() {
        let valid = resolved_episode(
            DecisionLifecycle::Applied,
            Some(ExecutionReceipt {
                receipt_id: 728,
                disposition: ExecutionDisposition::Applied,
                observed_cycle: 17,
                attribution: Some(ReceiptAttribution::local("actuation-broker")),
                ..ExecutionReceipt::default()
            }),
        );
        assert!(
            project_resolved_decision(&valid)
                .unwrap()
                .authority_eligible
        );
        for issue in 0..7 {
            let mut bad = valid.clone();
            match issue {
                0 => bad.envelope.lifecycle = DecisionLifecycle::Blocked,
                1 => {
                    bad.envelope.receipt.as_mut().unwrap().disposition = ExecutionDisposition::NoOp
                }
                2 => bad.envelope.receipt.as_mut().unwrap().receipt_id = 0,
                3 => {
                    bad.envelope.receipt.as_mut().unwrap().attribution =
                        Some(ReceiptAttribution::Imported)
                }
                4 => bad.settled_cycle = 16,
                5 => bad.envelope.id = DecisionId(valid.id.0 + 1),
                _ => bad.lifecycle = DecisionLifecycle::Executing,
            }
            let projected = project_resolved_decision(&bad).unwrap();
            assert!(
                !projected.authority_eligible,
                "invalid applied proof {issue}"
            );
        }
        let mut missing = valid;
        missing.envelope.receipt = None;
        assert!(
            !project_resolved_decision(&missing)
                .unwrap()
                .authority_eligible
        );
    }

    #[test]
    fn restored_empirical_conflict_denies_applied_and_reverted_survival_authority() {
        let mut applied = resolved_episode(
            DecisionLifecycle::Applied,
            Some(ExecutionReceipt {
                disposition: ExecutionDisposition::Applied,
                observed_cycle: 17,
                attribution: Some(ReceiptAttribution::local("actuation-broker")),
                ..ExecutionReceipt::default()
            }),
        );
        applied.authority_eligible = true; // stale copy from before reconciliation
        applied.envelope.empirical_conflict = true;
        let applied_projection = project_resolved_decision(&applied).unwrap();
        assert_eq!(applied_projection.disposition, DecisionDisposition::Applied);
        assert!(!applied_projection.authority_eligible);

        let mut reverted = resolved_episode(
            DecisionLifecycle::Reverted,
            Some(ExecutionReceipt {
                disposition: ExecutionDisposition::Reverted,
                observed_cycle: 17,
                attribution: Some(ReceiptAttribution::local("actuation-broker")),
                ..ExecutionReceipt::default()
            }),
        );
        reverted.envelope.exploration = Some(committed_interaction_treatment());
        assert!(
            !project_resolved_decision(&reverted)
                .unwrap()
                .authority_eligible
        );
        reverted.envelope.empirical_conflict = true;
        let reverted_projection = project_resolved_decision(&reverted).unwrap();
        assert_eq!(
            reverted_projection.disposition,
            DecisionDisposition::Reverted
        );
        assert!(!reverted_projection.authority_eligible);
    }

    fn resolved_episode(
        lifecycle: DecisionLifecycle,
        receipt: Option<ExecutionReceipt>,
    ) -> ResolvedDecisionEpisode {
        let id = DecisionId(91);
        ResolvedDecisionEpisode {
            id,
            lifecycle: DecisionLifecycle::Settled,
            settled_cycle: 19,
            authority_eligible: true,
            envelope: DecisionEnvelope {
                id,
                proposed_cycle: 11,
                lifecycle,
                receipt,
                ..DecisionEnvelope::default()
            },
        }
    }

    #[test]
    fn shutdown_flush_persists_a_final_censored_active_episode() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("survival_evolution.json");
        let mut runtime = SurvivalEvolutionRuntime::load_or_new(&path, InstallationId(77), 3);
        let snapshot = world(1);
        let signal = IncidentSignal::new(IncidentKind::Memory, 0.9, 1.0, 9, 10).unwrap();
        runtime.tick(SurvivalRuntimeTickInput {
            world: &snapshot,
            cycle: 1,
            monotonic_ms: 10,
            p95_ms: 30.0,
            health: SurvivalHealthSnapshot::default(),
            signals: &[signal],
            sources: SurvivalSourceAvailability::default(),
            permit: None,
        });

        // Put the writer in its cooldown explicitly: opening an incident
        // alone need not advance the persisted closed-episode revision.
        runtime.checkpointed_revision = runtime.engine.persistence_revision().wrapping_sub(1);
        assert!(runtime.checkpoint_if_dirty_at(Instant::now()));
        assert!(!runtime.checkpoint_if_dirty_at(Instant::now()));

        let shutdown = runtime.shutdown_flush(11, Duration::from_secs(1));
        assert!(shutdown.persisted);
        assert!(shutdown.worker_stopped);
        assert!(shutdown.completions.is_empty());
        let restored = load_survival_evolution_state(
            &path,
            InstallationId(77),
            3,
            SURVIVAL_CONTEXT_SCHEMA_VERSION,
        );
        assert_eq!(restored.episodes.len(), 1);
        assert_eq!(
            restored.episodes[0].closure,
            Some(EpisodeClosure::Censored(CensorReason::Shutdown))
        );
    }

    #[test]
    fn survival_checkpoints_coalesce_continuously_dirty_cycles() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("survival.json");
        let mut runtime = SurvivalEvolutionRuntime::load_or_new(&path, InstallationId(77), 3);
        let started = Instant::now();
        runtime.checkpointed_revision = u64::MAX;
        assert!(runtime.checkpoint_if_dirty_at(started));
        // Flush is a worker barrier so the assertion below exercises the
        // cadence guard, rather than depending on a busy writer's timing.
        assert!(runtime.checkpoint_writer.flush(
            runtime.engine.persisted_state_for(InstallationId(77), 3),
            Duration::from_secs(1),
        ));
        for millis in (100..60_000).step_by(100) {
            runtime.checkpointed_revision = u64::MAX;
            assert!(!runtime.checkpoint_if_dirty_at(started + Duration::from_millis(millis)));
        }
        assert!(runtime.checkpoint_if_dirty_at(started + SURVIVAL_CHECKPOINT_INTERVAL));
        assert!(
            runtime
                .shutdown_flush(60_000, Duration::from_secs(1))
                .persisted
        );
        assert!(!runtime.checkpoint_if_dirty_at(started + Duration::from_secs(120)));
    }

    #[test]
    fn survival_checkpoint_retries_failed_write_without_a_new_revision() {
        let directory = tempfile::tempdir().unwrap();
        let parent = directory.path().join("blocked");
        std::fs::write(&parent, b"not a directory").unwrap();
        let path = parent.join("survival.json");
        let mut runtime = SurvivalEvolutionRuntime::load_or_new(&path, InstallationId(77), 3);
        let started = Instant::now();
        runtime.checkpointed_revision = u64::MAX;
        assert!(runtime.checkpoint_if_dirty_at(started));
        let deadline = Instant::now() + Duration::from_secs(1);
        while runtime.checkpoint_writer.failure_total() == 0 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(runtime.checkpoint_writer.failure_total(), 1);
        assert_eq!(
            runtime.checkpointed_revision,
            runtime.engine.persistence_revision()
        );
        assert!(!runtime.checkpoint_if_dirty_at(started + Duration::from_secs(59)));
        std::fs::remove_file(&parent).unwrap();
        std::fs::create_dir(&parent).unwrap();
        assert!(runtime.checkpoint_if_dirty_at(started + SURVIVAL_CHECKPOINT_INTERVAL));
        assert!(
            runtime
                .shutdown_flush(60_000, Duration::from_secs(1))
                .persisted
        );
        assert!(path.is_file());
    }
}

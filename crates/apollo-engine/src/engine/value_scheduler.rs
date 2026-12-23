//! Fixed, deterministic admission for optional Apollo computation.
//!
//! The scheduler owns only optional compute permits. It has no closures,
//! models, process handles, effects, or action authority. All ranking math is
//! bounded integer arithmetic so a malformed cost or signal cannot create an
//! accidental budget surplus.

use std::cmp::Ordering;
use std::time::Instant;

use serde::{Deserialize, Serialize};

use super::cycle_snapshot::{CycleContextSnapshot, SnapshotId, SnapshotIdentity};
use super::self_improvement_foundry::ImprovementFamily;

pub const MAX_JOBS: usize = 64;
pub const MAX_SELECTED_PER_CYCLE: usize = 16;
pub const MAX_DEPENDENCIES_PER_JOB: usize = 4;
pub const MAX_IN_FLIGHT_OPTIONAL: usize = 4;
pub const MAX_COMPLETIONS_PER_CYCLE: usize = 64;
pub const MIN_COST_ESTIMATE_US: u64 = 50;
pub const MAX_JOB_SLICE_US: u64 = 60_000;
pub const NOMINAL_BUDGET_US: u64 = 150_000;
pub const GUARDED_BUDGET_US: u64 = 100_000;
pub const CONSTRAINED_BUDGET_US: u64 = 60_000;

const SCORE_SCALE: u64 = 1_000_000;
const Q_MAX: u64 = 10_000;
const JOB_COUNT: usize = 11;
const MAX_NON_TERMINAL_COMPLETIONS_PER_CYCLE: usize =
    MAX_COMPLETIONS_PER_CYCLE - MAX_IN_FLIGHT_OPTIONAL;

/// Work classes are accounting boundaries only. Control work remains on the
/// daemon's mandatory path and is never admitted by this optional scheduler.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CognitiveWorkTier {
    Control,
    Decision,
    Research,
}

impl CognitiveWorkTier {
    pub const ALL: [Self; 3] = [Self::Control, Self::Decision, Self::Research];

    pub const fn index(self) -> usize {
        match self {
            Self::Control => 0,
            Self::Decision => 1,
            Self::Research => 2,
        }
    }
}

/// Shadow-only budget report. Quotas are diagnostics and cannot authorize
/// work; actual time is accumulated only from accepted worker completions.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CognitiveTierBudget {
    pub quota_us: u64,
    pub due_jobs: u64,
    pub selected_jobs: u64,
    pub deferred_jobs: u64,
    pub predicted_us: u64,
    pub actual_us_total: u64,
    /// Accepted worker time since the preceding scheduler report, not lifetime.
    pub actual_us_window: u64,
    pub cancelled_jobs_total: u64,
    pub cancelled_jobs_window: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CognitiveTierUsageWindow {
    pub actual_us_by_tier: [u64; 3],
    pub cancelled_by_tier: [u64; 3],
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CognitiveBudgetSnapshot {
    pub shadow: bool,
    pub total_optional_budget_us: u64,
    pub control_p95_us: u64,
    /// Due jobs that have no connected daemon consumer and cannot be handed off.
    pub unwired_due_jobs: u64,
    pub unwired_due_by_tier: [u64; 3],
    /// Concrete missing consumers, bounded by JobId::ALL at publication.
    pub unwired_due_job_ids: Vec<JobId>,
    pub control: CognitiveTierBudget,
    pub decision: CognitiveTierBudget,
    pub research: CognitiveTierBudget,
    pub blocker: String,
}

impl CognitiveBudgetSnapshot {
    pub fn tier(&self, tier: CognitiveWorkTier) -> &CognitiveTierBudget {
        match tier {
            CognitiveWorkTier::Control => &self.control,
            CognitiveWorkTier::Decision => &self.decision,
            CognitiveWorkTier::Research => &self.research,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum JobId {
    GpuImagination,
    ReflexReasoningRefresh,
    WorldModelRefresh,
    AisRuntimeRefresh,
    HardwarePrediction,
    HoltWintersRefresh,
    PageReclaimRefresh,
    PlannerAdviceRefresh,
    PeriodicLearningMaintenance,
    TelemetryFlush,
    /// Bounded, off-cycle survival strategy simulation. The scheduler only
    /// admits a permit; the worker remains data-only and has no action path.
    SurvivalSimulation,
}

impl JobId {
    pub const ALL: [Self; JOB_COUNT] = [
        Self::GpuImagination,
        Self::ReflexReasoningRefresh,
        Self::WorldModelRefresh,
        Self::AisRuntimeRefresh,
        Self::HardwarePrediction,
        Self::HoltWintersRefresh,
        Self::PageReclaimRefresh,
        Self::PlannerAdviceRefresh,
        Self::PeriodicLearningMaintenance,
        Self::TelemetryFlush,
        Self::SurvivalSimulation,
    ];

    pub const fn index(self) -> usize {
        match self {
            Self::GpuImagination => 0,
            Self::ReflexReasoningRefresh => 1,
            Self::WorldModelRefresh => 2,
            Self::AisRuntimeRefresh => 3,
            Self::HardwarePrediction => 4,
            Self::HoltWintersRefresh => 5,
            Self::PageReclaimRefresh => 6,
            Self::PlannerAdviceRefresh => 7,
            Self::PeriodicLearningMaintenance => 8,
            Self::TelemetryFlush => 9,
            Self::SurvivalSimulation => 10,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::GpuImagination => "gpu-imagination",
            Self::ReflexReasoningRefresh => "reflex-reasoning-refresh",
            Self::WorldModelRefresh => "world-model-refresh",
            Self::AisRuntimeRefresh => "ais-runtime-refresh",
            Self::HardwarePrediction => "hardware-prediction",
            Self::HoltWintersRefresh => "holt-winters-refresh",
            Self::PageReclaimRefresh => "page-reclaim-refresh",
            Self::PlannerAdviceRefresh => "planner-advice-refresh",
            Self::PeriodicLearningMaintenance => "periodic-learning-maintenance",
            Self::TelemetryFlush => "telemetry-flush",
            Self::SurvivalSimulation => "survival-simulation",
        }
    }

    pub fn descriptor(self) -> JobDescriptor {
        JobDescriptor::ALL[self.index()]
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JobDescriptor {
    pub id: JobId,
    pub tier: CognitiveWorkTier,
    pub base_value_q: u32,
    pub target_max_interval_us: u64,
    pub static_floor_us: u64,
    pub dependencies: &'static [JobId],
}

impl JobDescriptor {
    pub const ALL: [Self; JOB_COUNT] = [
        Self {
            id: JobId::GpuImagination,
            tier: CognitiveWorkTier::Research,
            base_value_q: 8_500,
            target_max_interval_us: 10_000_000,
            static_floor_us: 4_000,
            dependencies: &[],
        },
        Self {
            id: JobId::ReflexReasoningRefresh,
            tier: CognitiveWorkTier::Decision,
            base_value_q: 9_800,
            target_max_interval_us: 2_000_000,
            static_floor_us: 2_000,
            dependencies: &[],
        },
        Self {
            id: JobId::WorldModelRefresh,
            tier: CognitiveWorkTier::Decision,
            base_value_q: 8_900,
            target_max_interval_us: 5_000_000,
            static_floor_us: 6_000,
            dependencies: &[],
        },
        Self {
            id: JobId::AisRuntimeRefresh,
            tier: CognitiveWorkTier::Decision,
            base_value_q: 7_000,
            target_max_interval_us: 30_000_000,
            static_floor_us: 1_500,
            dependencies: &[],
        },
        Self {
            id: JobId::HardwarePrediction,
            tier: CognitiveWorkTier::Decision,
            base_value_q: 7_600,
            target_max_interval_us: 5_000_000,
            static_floor_us: 3_000,
            dependencies: &[],
        },
        Self {
            id: JobId::HoltWintersRefresh,
            tier: CognitiveWorkTier::Decision,
            base_value_q: 7_800,
            target_max_interval_us: 5_000_000,
            static_floor_us: 1_000,
            dependencies: &[],
        },
        Self {
            id: JobId::PageReclaimRefresh,
            tier: CognitiveWorkTier::Decision,
            base_value_q: 8_100,
            target_max_interval_us: 2_000_000,
            static_floor_us: 2_500,
            dependencies: &[],
        },
        Self {
            id: JobId::PlannerAdviceRefresh,
            tier: CognitiveWorkTier::Decision,
            base_value_q: 8_000,
            target_max_interval_us: 5_000_000,
            static_floor_us: 2_500,
            dependencies: &[],
        },
        Self {
            id: JobId::PeriodicLearningMaintenance,
            tier: CognitiveWorkTier::Research,
            base_value_q: 5_500,
            target_max_interval_us: 60_000_000,
            static_floor_us: 5_000,
            dependencies: &[],
        },
        Self {
            id: JobId::TelemetryFlush,
            tier: CognitiveWorkTier::Research,
            base_value_q: 6_500,
            target_max_interval_us: 10_000_000,
            static_floor_us: 750,
            dependencies: &[],
        },
        Self {
            id: JobId::SurvivalSimulation,
            tier: CognitiveWorkTier::Research,
            // Keep Reflex above this optional worker even when a closed
            // incident gives Survival a strong urgency signal.
            base_value_q: 8_500,
            target_max_interval_us: 5_000_000,
            static_floor_us: 6_000,
            dependencies: &[],
        },
    ];
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SchedulerLevel {
    Nominal,
    Guarded,
    Constrained,
}

impl Default for SchedulerLevel {
    fn default() -> Self {
        Self::Nominal
    }
}

impl SchedulerLevel {
    pub const fn budget_us(self) -> u64 {
        match self {
            Self::Nominal => NOMINAL_BUDGET_US,
            Self::Guarded => GUARDED_BUDGET_US,
            Self::Constrained => CONSTRAINED_BUDGET_US,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SchedulerPhase {
    Shadow,
    Active,
    Disabled,
}

impl Default for SchedulerPhase {
    fn default() -> Self {
        Self::Shadow
    }
}

impl SchedulerPhase {
    pub const fn should_execute(self) -> bool {
        matches!(self, Self::Active)
    }
}

#[derive(Debug, Clone)]
pub struct SchedulerInputs {
    pub level: SchedulerLevel,
    pub due: [bool; MAX_JOBS],
    pub signal_q: [u16; MAX_JOBS],
    pub elapsed_since_success_us: [u64; MAX_JOBS],
    pub consecutive_budget_skips: [u32; MAX_JOBS],
    pub cost_estimate_us: [Option<f64>; MAX_JOBS],
    /// Producer-owned revision of each job's model or policy payload.
    /// Zero means that the producer has no separately versioned payload.
    pub model_revision: [u64; MAX_JOBS],
    pub in_flight: usize,
    pub kill_switch: bool,
    pub sleeping: bool,
    /// Scale in (0.5, 1.0] applied after a promoted generation or a live
    /// canary treatment arm. OptionalCadence shrinks the global budget;
    /// other Foundry families inflate only their jobs' costs.
    pub rsi_optional_budget_scale: f64,
    pub rsi_family: ImprovementFamily,
}

impl Default for SchedulerInputs {
    fn default() -> Self {
        Self {
            level: SchedulerLevel::Nominal,
            due: [false; MAX_JOBS],
            signal_q: [0; MAX_JOBS],
            elapsed_since_success_us: [0; MAX_JOBS],
            consecutive_budget_skips: [0; MAX_JOBS],
            cost_estimate_us: [None; MAX_JOBS],
            model_revision: [0; MAX_JOBS],
            in_flight: 0,
            kill_switch: false,
            sleeping: false,
            rsi_optional_budget_scale: 1.0,
            rsi_family: ImprovementFamily::OptionalCadence,
        }
    }
}

impl SchedulerInputs {
    pub fn nominal_all_due() -> Self {
        Self::all_due(SchedulerLevel::Nominal)
    }

    pub fn guarded_all_due() -> Self {
        Self::all_due(SchedulerLevel::Guarded)
    }

    pub fn constrained_all_due() -> Self {
        Self::all_due(SchedulerLevel::Constrained)
    }

    pub fn all_due(level: SchedulerLevel) -> Self {
        let mut inputs = Self {
            level,
            ..Self::default()
        };
        for job in JobId::ALL {
            inputs.due[job.index()] = true;
            inputs.elapsed_since_success_us[job.index()] = job.descriptor().target_max_interval_us;
        }
        inputs
    }

    pub fn with_due_jobs(level: SchedulerLevel, jobs: &[JobId]) -> Self {
        let mut inputs = Self {
            level,
            ..Self::default()
        };
        for &job in jobs.iter().take(MAX_JOBS) {
            inputs.due[job.index()] = true;
            inputs.elapsed_since_success_us[job.index()] = job.descriptor().target_max_interval_us;
        }
        inputs
    }

    pub fn set_due(&mut self, job: JobId, due: bool) {
        self.due[job.index()] = due;
        if due && self.elapsed_since_success_us[job.index()] == 0 {
            self.elapsed_since_success_us[job.index()] = job.descriptor().target_max_interval_us;
        }
    }

    pub fn set_signal_q(&mut self, job: JobId, signal_q: u16) {
        self.signal_q[job.index()] = u64::from(signal_q).min(Q_MAX) as u16;
    }

    pub fn set_signal(&mut self, job: JobId, signal: f64) {
        self.signal_q[job.index()] = sanitize_signal(signal) as u16;
    }

    pub fn set_elapsed_since_success_us(&mut self, job: JobId, elapsed_us: u64) {
        self.elapsed_since_success_us[job.index()] = elapsed_us;
    }

    pub fn set_consecutive_budget_skips(&mut self, job: JobId, skips: u32) {
        self.consecutive_budget_skips[job.index()] = skips;
    }

    pub fn set_cost_estimate_us(&mut self, job: JobId, estimate_us: f64) {
        self.cost_estimate_us[job.index()] = Some(estimate_us);
    }

    pub fn set_model_revision(&mut self, job: JobId, revision: u64) {
        self.model_revision[job.index()] = revision;
    }

    pub fn with_in_flight(mut self, in_flight: usize) -> Self {
        self.in_flight = in_flight;
        self
    }

    pub fn with_kill_switch(mut self, kill_switch: bool) -> Self {
        self.kill_switch = kill_switch;
        self
    }

    pub fn with_sleeping(mut self, sleeping: bool) -> Self {
        self.sleeping = sleeping;
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobPermit {
    pub job: JobId,
    pub snapshot_id: SnapshotId,
    pub workload_id: u64,
    pub capability_revision: u64,
    pub thermal_power_revision: u64,
    pub process_identity_revision: u64,
    pub generation: u64,
    pub model_revision: u64,
    pub submitted_mono_us: u64,
    pub deadline_mono_us: u64,
    pub predicted_us: u64,
    pub value_q: u64,
    pub score_q: u64,
    pub dependencies: &'static [JobId],
    pub should_execute: bool,
}

impl JobPermit {
    pub fn identity(&self) -> SnapshotIdentity {
        SnapshotIdentity {
            snapshot_id: self.snapshot_id,
            workload_id: self.workload_id,
            capability_revision: self.capability_revision,
            thermal_power_revision: self.thermal_power_revision,
            process_identity_revision: self.process_identity_revision,
        }
    }

    pub fn job_id(&self) -> JobId {
        self.job
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum JobCompletionStatus {
    Succeeded,
    Failed,
    Cancelled,
    TimedOut,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobCompletion {
    pub job: JobId,
    pub snapshot_id: SnapshotId,
    pub workload_id: u64,
    pub capability_revision: u64,
    pub thermal_power_revision: u64,
    pub process_identity_revision: u64,
    pub generation: u64,
    pub model_revision: u64,
    pub deadline_mono_us: u64,
    pub completed_mono_us: u64,
    pub elapsed_us: u32,
    pub status: JobCompletionStatus,
}

impl JobCompletion {
    pub fn from_permit(
        permit: &JobPermit,
        completed_mono_us: u64,
        elapsed_us: u32,
        status: JobCompletionStatus,
    ) -> Self {
        Self {
            job: permit.job,
            snapshot_id: permit.snapshot_id,
            workload_id: permit.workload_id,
            capability_revision: permit.capability_revision,
            thermal_power_revision: permit.thermal_power_revision,
            process_identity_revision: permit.process_identity_revision,
            generation: permit.generation,
            model_revision: permit.model_revision,
            deadline_mono_us: permit.deadline_mono_us,
            completed_mono_us,
            elapsed_us,
            status,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompletionDisposition {
    Accepted,
    Stale,
    Capacity,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SchedulerPlan {
    pub level: SchedulerLevel,
    pub budget_us: u64,
    pub predicted_us: u64,
    pub eligible_jobs: usize,
    pub selected_jobs: usize,
    pub in_flight_jobs: usize,
    pub should_execute: bool,
    pub selection_latency_us: u64,
    pub permits: Vec<JobPermit>,
}

impl Default for SchedulerPlan {
    fn default() -> Self {
        Self {
            level: SchedulerLevel::Nominal,
            budget_us: NOMINAL_BUDGET_US,
            predicted_us: 0,
            eligible_jobs: 0,
            selected_jobs: 0,
            in_flight_jobs: 0,
            should_execute: false,
            selection_latency_us: 0,
            permits: Vec::new(),
        }
    }
}

/// Single-consumer, bounded handoff of executable optional work.
///
/// Construction is restricted to an executable scheduler plan so shadow
/// observations can never be mistaken for daemon work.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SchedulerHandoffBatch {
    permits: Vec<JobPermit>,
}

impl SchedulerHandoffBatch {
    pub fn from_plan(plan: &SchedulerPlan) -> Option<Self> {
        if !plan.should_execute {
            return None;
        }
        Self::from_permits(plan.permits.clone())
    }

    fn from_permits(permits: Vec<JobPermit>) -> Option<Self> {
        if permits.is_empty() || permits.len() > MAX_IN_FLIGHT_OPTIONAL {
            return None;
        }
        let identity = permits[0].identity();
        let mut jobs = [false; MAX_JOBS];
        if permits.iter().any(|permit| {
            let duplicate = jobs[permit.job.index()];
            jobs[permit.job.index()] = true;
            !permit.should_execute || permit.identity() != identity || duplicate
        }) {
            return None;
        }
        Some(Self { permits })
    }

    pub fn permits(&self) -> &[JobPermit] {
        &self.permits
    }

    pub fn len(&self) -> usize {
        self.permits.len()
    }

    pub fn is_empty(&self) -> bool {
        self.permits.is_empty()
    }

    /// A planning-time Survival selection is only a budget reservation, not
    /// an executable permit. The real short-lived grant must be issued by the
    /// same scheduler immediately before the optional worker is dispatched.
    /// The other jobs retain their original (unmodified) deadline/claim path.
    pub fn partition_deferred_survival(self) -> (Option<JobPermit>, Option<Self>) {
        let mut deferred = None;
        let mut immediate = Vec::with_capacity(self.permits.len());
        for permit in self.permits {
            if permit.job == JobId::SurvivalSimulation {
                deferred = Some(permit);
            } else {
                immediate.push(permit);
            }
        }
        (deferred, Self::from_permits(immediate))
    }

    fn into_permits(self) -> Vec<JobPermit> {
        self.permits
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ValueSchedulerMetrics {
    pub phase: SchedulerPhase,
    pub registered_jobs: u64,
    pub eligible_jobs: u64,
    pub selected_jobs: u64,
    pub selected_total: u64,
    pub in_flight_jobs: u64,
    pub budget_us: u64,
    pub predicted_us: u64,
    pub actual_us: u64,
    pub completed_actual_us_total_by_tier: [u64; 3],
    pub cancelled_total_by_tier: [u64; 3],
    pub selection_latency_us: u64,
    pub max_selection_latency_us: u64,
    pub completed_total: u64,
    pub success_total: u64,
    pub failed_total: u64,
    pub cancelled_total: u64,
    pub handoff_discarded_total: u64,
    pub timed_out_total: u64,
    pub expired_active_total: u64,
    pub stale_total: u64,
    pub invalid_cost_total: u64,
    pub budget_skipped_total: u64,
    pub capacity_skipped_total: u64,
    pub running_skipped_total: u64,
    pub generation_overflow_total: u64,
    pub deadline_overflow_total: u64,
    pub foreign_snapshot_total: u64,
    pub regressive_snapshot_total: u64,
    pub completion_capacity_dropped_total: u64,
    pub completions_seen: u64,
}

impl Default for ValueSchedulerMetrics {
    fn default() -> Self {
        Self {
            phase: SchedulerPhase::Shadow,
            registered_jobs: JOB_COUNT as u64,
            eligible_jobs: 0,
            selected_jobs: 0,
            selected_total: 0,
            in_flight_jobs: 0,
            budget_us: NOMINAL_BUDGET_US,
            predicted_us: 0,
            actual_us: 0,
            completed_actual_us_total_by_tier: [0; 3],
            cancelled_total_by_tier: [0; 3],
            selection_latency_us: 0,
            max_selection_latency_us: 0,
            completed_total: 0,
            success_total: 0,
            failed_total: 0,
            cancelled_total: 0,
            handoff_discarded_total: 0,
            timed_out_total: 0,
            expired_active_total: 0,
            stale_total: 0,
            invalid_cost_total: 0,
            budget_skipped_total: 0,
            capacity_skipped_total: 0,
            running_skipped_total: 0,
            generation_overflow_total: 0,
            deadline_overflow_total: 0,
            foreign_snapshot_total: 0,
            regressive_snapshot_total: 0,
            completion_capacity_dropped_total: 0,
            completions_seen: 0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PermitIdentity {
    identity: SnapshotIdentity,
    generation: u64,
    model_revision: u64,
    submitted_mono_us: u64,
    deadline_mono_us: u64,
    lifecycle: PermitLifecycle,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PermitLifecycle {
    Pending,
    Running,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PendingRelease {
    Discarded,
    ClaimExpired,
}

#[derive(Debug, Clone, Copy, Default)]
struct JobState {
    generation: u64,
    ewma_us: u64,
    last_observed_us: u64,
    last_success_sequence: u64,
    active: Option<PermitIdentity>,
}

#[derive(Debug, Clone, Copy)]
struct Candidate {
    job: JobId,
    descriptor: JobDescriptor,
    freshness_q: u64,
    value_q: u64,
    cost_us: u64,
    score_q: u64,
    oldest_success: u64,
}

pub struct ValueScheduler {
    phase: SchedulerPhase,
    jobs: [JobState; MAX_JOBS],
    metrics: ValueSchedulerMetrics,
    current_snapshot: Option<SnapshotIdentity>,
    reported_actual_us_by_tier: [u64; 3],
    reported_cancelled_by_tier: [u64; 3],
}

impl ValueScheduler {
    pub fn new(phase: SchedulerPhase) -> Self {
        let metrics = ValueSchedulerMetrics {
            phase,
            ..Default::default()
        };
        Self {
            phase,
            jobs: [JobState::default(); MAX_JOBS],
            metrics,
            current_snapshot: None,
            reported_actual_us_by_tier: [0; 3],
            reported_cancelled_by_tier: [0; 3],
        }
    }

    pub fn phase(&self) -> SchedulerPhase {
        self.phase
    }

    pub fn set_phase(&mut self, phase: SchedulerPhase) {
        self.phase = phase;
        self.metrics.phase = phase;
    }

    pub fn metrics(&self) -> &ValueSchedulerMetrics {
        &self.metrics
    }

    /// Returns accepted worker usage since the previous scheduler report.
    /// Lifetime counters remain available separately for trend reporting.
    pub fn take_completed_tier_usage_window(&mut self) -> CognitiveTierUsageWindow {
        let mut window = CognitiveTierUsageWindow::default();
        for index in 0..CognitiveWorkTier::ALL.len() {
            window.actual_us_by_tier[index] = self.metrics.completed_actual_us_total_by_tier[index]
                .saturating_sub(self.reported_actual_us_by_tier[index]);
            window.cancelled_by_tier[index] = self.metrics.cancelled_total_by_tier[index]
                .saturating_sub(self.reported_cancelled_by_tier[index]);
            self.reported_actual_us_by_tier[index] =
                self.metrics.completed_actual_us_total_by_tier[index];
            self.reported_cancelled_by_tier[index] = self.metrics.cancelled_total_by_tier[index];
        }
        window
    }

    pub fn estimated_cost_us(&self, job: JobId) -> u64 {
        let state = self.jobs[job.index()];
        let descriptor = job.descriptor();
        state
            .last_observed_us
            .max(state.ewma_us)
            .max(descriptor.static_floor_us)
            .clamp(MIN_COST_ESTIMATE_US, MAX_JOB_SLICE_US)
    }

    pub fn last_success_sequence(&self, job: JobId) -> Option<u64> {
        match self.jobs[job.index()].last_success_sequence {
            0 => None,
            sequence => Some(sequence),
        }
    }

    pub fn plan(
        &mut self,
        snapshot: &CycleContextSnapshot,
        inputs: SchedulerInputs,
    ) -> SchedulerPlan {
        let started = Instant::now();
        let scale = if inputs.rsi_optional_budget_scale.is_finite() {
            inputs.rsi_optional_budget_scale.clamp(0.50, 1.0)
        } else {
            1.0
        };
        let budget_scale = rsi_budget_scale(inputs.rsi_family, scale);
        let budget_us = ((inputs.level.budget_us() as f64) * budget_scale).round() as u64;
        if let Some(current) = self.current_snapshot {
            if snapshot.id.daemon_epoch != current.snapshot_id.daemon_epoch {
                self.metrics.foreign_snapshot_total =
                    self.metrics.foreign_snapshot_total.saturating_add(1);
                return self.rejected_plan(inputs.level, budget_us, started);
            }
            if snapshot.id.sequence <= current.snapshot_id.sequence {
                self.metrics.regressive_snapshot_total =
                    self.metrics.regressive_snapshot_total.saturating_add(1);
                return self.rejected_plan(inputs.level, budget_us, started);
            }
        }
        self.current_snapshot = Some(snapshot.identity());
        self.metrics.completions_seen = 0;
        self.metrics.actual_us = 0;
        self.expire_stale_active(snapshot.identity(), &inputs.model_revision);
        let blocked = self.phase == SchedulerPhase::Disabled
            || inputs.kill_switch
            || inputs.sleeping
            || snapshot.kill_switch
            || snapshot.sleeping;

        let mut candidates = Vec::with_capacity(JOB_COUNT);
        if !blocked {
            for job in JobId::ALL {
                let index = job.index();
                if !inputs.due[index] {
                    continue;
                }
                let descriptor = job.descriptor();
                let freshness_q = freshness_q(
                    inputs.elapsed_since_success_us[index],
                    descriptor.target_max_interval_us,
                );
                let signal_q = u64::from(inputs.signal_q[index]).min(Q_MAX);
                let starvation_q = u64::from(inputs.consecutive_budget_skips[index])
                    .saturating_mul(1_000)
                    .min(Q_MAX);
                let value_q = (4 * u64::from(descriptor.base_value_q)
                    + 3 * freshness_q
                    + 2 * signal_q
                    + starvation_q)
                    / 10;
                let (cost_us, invalid) = self.cost_for(job, inputs.cost_estimate_us[index]);
                if invalid {
                    self.metrics.invalid_cost_total =
                        self.metrics.invalid_cost_total.saturating_add(1);
                }
                let cost_us = rsi_inflated_cost_us(inputs.rsi_family, job, scale, cost_us);
                let score_q = value_q.saturating_mul(SCORE_SCALE) / cost_us.max(1);
                candidates.push(Candidate {
                    job,
                    descriptor,
                    freshness_q,
                    value_q,
                    cost_us,
                    score_q,
                    oldest_success: self.jobs[index].last_success_sequence,
                });
            }
        }

        candidates.sort_by(compare_candidates);
        let eligible_jobs = candidates.len();
        let internal_in_flight = self
            .jobs
            .iter()
            .filter(|state| state.active.is_some())
            .count();
        let in_flight_jobs = inputs.in_flight.max(internal_in_flight);
        let mut predicted_us = 0_u64;
        let mut selected = Vec::with_capacity(MAX_SELECTED_PER_CYCLE.min(JOB_COUNT));
        let mut selected_flags = [false; MAX_JOBS];
        let mut effective_in_flight = in_flight_jobs;
        let executable = self.phase.should_execute();

        if !blocked {
            for candidate in candidates {
                if selected.len() >= MAX_SELECTED_PER_CYCLE {
                    break;
                }
                let lifecycle = self.jobs[candidate.job.index()]
                    .active
                    .map(|active| active.lifecycle);
                if executable && lifecycle == Some(PermitLifecycle::Running) {
                    self.metrics.running_skipped_total =
                        self.metrics.running_skipped_total.saturating_add(1);
                    continue;
                }
                let replacing = executable && lifecycle == Some(PermitLifecycle::Pending);
                if executable && effective_in_flight >= MAX_IN_FLIGHT_OPTIONAL && !replacing {
                    self.metrics.capacity_skipped_total =
                        self.metrics.capacity_skipped_total.saturating_add(1);
                    continue;
                }
                if candidate.cost_us > budget_us.saturating_sub(predicted_us) {
                    self.metrics.budget_skipped_total =
                        self.metrics.budget_skipped_total.saturating_add(1);
                    continue;
                }
                if candidate
                    .descriptor
                    .dependencies
                    .iter()
                    .any(|dependency| !selected_flags[dependency.index()])
                {
                    self.metrics.budget_skipped_total =
                        self.metrics.budget_skipped_total.saturating_add(1);
                    continue;
                }
                let Some(generation) =
                    checked_next_generation(self.jobs[candidate.job.index()].generation)
                else {
                    self.metrics.generation_overflow_total =
                        self.metrics.generation_overflow_total.saturating_add(1);
                    continue;
                };
                let submitted_mono_us = snapshot.cut_completed_mono_us;
                let Some(deadline_mono_us) = submitted_mono_us.checked_add(candidate.cost_us)
                else {
                    self.metrics.deadline_overflow_total =
                        self.metrics.deadline_overflow_total.saturating_add(1);
                    continue;
                };
                if executable {
                    let state = &mut self.jobs[candidate.job.index()];
                    state.generation = generation;
                    let identity = snapshot.identity();
                    state.active = Some(PermitIdentity {
                        identity,
                        generation,
                        model_revision: inputs.model_revision[candidate.job.index()],
                        submitted_mono_us,
                        deadline_mono_us,
                        lifecycle: PermitLifecycle::Pending,
                    });
                    if !replacing {
                        effective_in_flight = effective_in_flight.saturating_add(1);
                    }
                }
                selected_flags[candidate.job.index()] = true;
                predicted_us = predicted_us.saturating_add(candidate.cost_us);
                selected.push(JobPermit {
                    job: candidate.job,
                    snapshot_id: snapshot.id,
                    workload_id: snapshot.workload_id,
                    capability_revision: snapshot.capability_revision,
                    thermal_power_revision: snapshot.thermal_power_revision,
                    process_identity_revision: snapshot.process_identity_revision,
                    generation,
                    model_revision: inputs.model_revision[candidate.job.index()],
                    submitted_mono_us,
                    deadline_mono_us,
                    predicted_us: candidate.cost_us,
                    value_q: candidate.value_q,
                    score_q: candidate.score_q,
                    dependencies: candidate.descriptor.dependencies,
                    should_execute: executable,
                });
            }
        }

        let selection_latency_us = started.elapsed().as_micros() as u64;
        self.metrics.eligible_jobs = eligible_jobs as u64;
        self.metrics.selected_jobs = selected.len() as u64;
        self.metrics.selected_total = self
            .metrics
            .selected_total
            .saturating_add(selected.len() as u64);
        self.metrics.in_flight_jobs = effective_in_flight as u64;
        self.metrics.budget_us = budget_us;
        self.metrics.predicted_us = predicted_us;
        self.metrics.selection_latency_us = selection_latency_us;
        self.metrics.max_selection_latency_us = self
            .metrics
            .max_selection_latency_us
            .max(selection_latency_us);

        SchedulerPlan {
            level: inputs.level,
            budget_us,
            predicted_us,
            eligible_jobs,
            selected_jobs: selected.len(),
            in_flight_jobs: effective_in_flight,
            should_execute: self.phase.should_execute() && !blocked,
            selection_latency_us,
            permits: selected,
        }
    }

    pub fn mark_running(&mut self, permit: &JobPermit) -> bool {
        let Some(active) = self.jobs[permit.job.index()].active.as_mut() else {
            return false;
        };
        if active.lifecycle != PermitLifecycle::Pending
            || active.identity != permit.identity()
            || active.generation != permit.generation
            || active.model_revision != permit.model_revision
            || active.submitted_mono_us != permit.submitted_mono_us
            || active.deadline_mono_us != permit.deadline_mono_us
        {
            return false;
        }
        active.lifecycle = PermitLifecycle::Running;
        true
    }

    /// Atomically claims the still-pending permits in one daemon handoff.
    /// Expired or superseded permits are omitted and cannot consume capacity.
    pub fn claim_handoff(
        &mut self,
        batch: SchedulerHandoffBatch,
        claimed_mono_us: u64,
    ) -> Option<SchedulerHandoffBatch> {
        let mut claimed = Vec::with_capacity(batch.len());
        for permit in batch.into_permits() {
            if claimed_mono_us > permit.deadline_mono_us {
                self.release_pending(&permit, PendingRelease::ClaimExpired);
            } else if self.mark_running(&permit) {
                claimed.push(permit);
            }
        }
        self.refresh_in_flight_metric();
        SchedulerHandoffBatch::from_permits(claimed)
    }

    /// Convert a *never executable* same-cycle Survival budget reservation
    /// into a fresh, one-use permit. This is a new issuance with a new
    /// generation and original budgeted cost, NOT extension of an expired
    /// executable permit. Only the daemon's owner may pass a fresh policy and
    /// hardware-protection gate. The reservation is consumed even on refusal.
    pub fn issue_deferred_survival(
        &mut self,
        reservation: JobPermit,
        issued_mono_us: u64,
        current: SnapshotIdentity,
        model_generation: u64,
        safe_now: bool,
    ) -> Option<JobPermit> {
        if reservation.job != JobId::SurvivalSimulation {
            return None;
        }
        let reserved = self.jobs[JobId::SurvivalSimulation.index()].active;
        let still_reserved = reserved.is_some_and(|active| {
            active.lifecycle == PermitLifecycle::Pending
                && active.identity == reservation.identity()
                && active.generation == reservation.generation
                && active.model_revision == reservation.model_revision
                && active.submitted_mono_us == reservation.submitted_mono_us
                && active.deadline_mono_us == reservation.deadline_mono_us
        });
        if !still_reserved {
            return None;
        }
        let authorized = self.phase == SchedulerPhase::Active
            && safe_now
            && reservation.should_execute
            && self.current_snapshot == Some(current)
            && reservation.identity() == current
            && reservation.model_revision == model_generation
            && reservation.predicted_us >= JobId::SurvivalSimulation.descriptor().static_floor_us
            && reservation.predicted_us <= self.metrics.budget_us
            && reservation
                .deadline_mono_us
                .checked_sub(reservation.submitted_mono_us)
                == Some(reservation.predicted_us);
        let fresh = if authorized {
            checked_next_generation(reservation.generation).and_then(|generation| {
                let deadline = issued_mono_us.checked_add(reservation.predicted_us)?;
                Some((generation, deadline))
            })
        } else {
            None
        };
        let Some((generation, deadline_mono_us)) = fresh else {
            self.release_pending(&reservation, PendingRelease::Discarded);
            self.refresh_in_flight_metric();
            return None;
        };
        let mut permit = reservation;
        permit.generation = generation;
        permit.submitted_mono_us = issued_mono_us;
        permit.deadline_mono_us = deadline_mono_us;
        let state = &mut self.jobs[JobId::SurvivalSimulation.index()];
        state.generation = generation;
        state.active = Some(PermitIdentity {
            identity: current,
            generation,
            model_revision: permit.model_revision,
            submitted_mono_us: issued_mono_us,
            deadline_mono_us,
            lifecycle: PermitLifecycle::Running,
        });
        self.refresh_in_flight_metric();
        Some(permit)
    }

    pub fn discard_deferred_survival(&mut self, reservation: JobPermit) -> bool {
        if reservation.job != JobId::SurvivalSimulation {
            return false;
        }
        let discarded = self.release_pending(&reservation, PendingRelease::Discarded);
        if discarded {
            self.refresh_in_flight_metric();
        }
        discarded
    }

    /// Cancels work that was published but never claimed by the daemon.
    pub fn discard_handoff(&mut self, batch: SchedulerHandoffBatch) -> usize {
        let discarded = batch
            .into_permits()
            .into_iter()
            .filter(|permit| self.release_pending(permit, PendingRelease::Discarded))
            .count();
        self.refresh_in_flight_metric();
        discarded
    }

    pub fn complete(&mut self, completion: JobCompletion) -> CompletionDisposition {
        let active = self.jobs[completion.job.index()].active;
        let permit_matches = active.is_some_and(|active| {
            active.lifecycle == PermitLifecycle::Running
                && active.identity.snapshot_id == completion.snapshot_id
                && active.identity.workload_id == completion.workload_id
                && active.identity.capability_revision == completion.capability_revision
                && active.identity.thermal_power_revision == completion.thermal_power_revision
                && active.identity.process_identity_revision == completion.process_identity_revision
                && active.generation == completion.generation
                && active.model_revision == completion.model_revision
                && active.deadline_mono_us == completion.deadline_mono_us
        });
        let revision_is_current = self.current_snapshot.is_some_and(|current| {
            current.snapshot_id.daemon_epoch == completion.snapshot_id.daemon_epoch
                && current.snapshot_id.sequence >= completion.snapshot_id.sequence
                && current
                    .snapshot_id
                    .sequence
                    .saturating_sub(completion.snapshot_id.sequence)
                    <= 2
        });
        let identity_matches = active.is_some_and(|active| {
            revision_is_current
                && permit_matches
                && completion.completed_mono_us >= active.submitted_mono_us
                && completion.completed_mono_us <= active.deadline_mono_us
        });
        if !identity_matches {
            // A terminal response for the exact running permit must release its
            // slot even when it missed the acceptance deadline. Its output is
            // still stale and therefore never reaches a consumer.
            if permit_matches {
                self.jobs[completion.job.index()].active = None;
                self.refresh_in_flight_metric();
                self.metrics.timed_out_total = self.metrics.timed_out_total.saturating_add(1);
                self.metrics.expired_active_total =
                    self.metrics.expired_active_total.saturating_add(1);
                self.metrics.stale_total = self.metrics.stale_total.saturating_add(1);
                return CompletionDisposition::Stale;
            }
            if self.metrics.completions_seen as usize >= MAX_NON_TERMINAL_COMPLETIONS_PER_CYCLE {
                self.metrics.completion_capacity_dropped_total = self
                    .metrics
                    .completion_capacity_dropped_total
                    .saturating_add(1);
                return CompletionDisposition::Capacity;
            }
            self.metrics.completions_seen = self.metrics.completions_seen.saturating_add(1);
            self.metrics.stale_total = self.metrics.stale_total.saturating_add(1);
            return CompletionDisposition::Stale;
        }
        if self.metrics.completions_seen as usize >= MAX_COMPLETIONS_PER_CYCLE {
            self.metrics.completion_capacity_dropped_total = self
                .metrics
                .completion_capacity_dropped_total
                .saturating_add(1);
            return CompletionDisposition::Capacity;
        }
        self.metrics.completions_seen = self.metrics.completions_seen.saturating_add(1);

        self.jobs[completion.job.index()].active = None;
        self.refresh_in_flight_metric();
        self.metrics.completed_total = self.metrics.completed_total.saturating_add(1);
        self.metrics.actual_us = self
            .metrics
            .actual_us
            .saturating_add(u64::from(completion.elapsed_us));
        let tier_index = completion.job.descriptor().tier.index();
        self.metrics.completed_actual_us_total_by_tier[tier_index] =
            self.metrics.completed_actual_us_total_by_tier[tier_index]
                .saturating_add(u64::from(completion.elapsed_us));
        // A permit returned before preparation is not a measured zero-cost run.
        if completion.status != JobCompletionStatus::Cancelled || completion.elapsed_us != 0 {
            self.update_cost(completion.job, completion.elapsed_us);
        }
        match completion.status {
            JobCompletionStatus::Succeeded => {
                self.jobs[completion.job.index()].last_success_sequence =
                    completion.snapshot_id.sequence;
                self.metrics.success_total = self.metrics.success_total.saturating_add(1);
            }
            JobCompletionStatus::Failed => {
                self.metrics.failed_total = self.metrics.failed_total.saturating_add(1)
            }
            JobCompletionStatus::Cancelled => {
                self.metrics.cancelled_total_by_tier[tier_index] =
                    self.metrics.cancelled_total_by_tier[tier_index].saturating_add(1);
                self.metrics.cancelled_total = self.metrics.cancelled_total.saturating_add(1)
            }
            JobCompletionStatus::TimedOut => {
                self.metrics.timed_out_total = self.metrics.timed_out_total.saturating_add(1)
            }
        }
        CompletionDisposition::Accepted
    }

    fn release_pending(&mut self, permit: &JobPermit, release: PendingRelease) -> bool {
        let active = self.jobs[permit.job.index()].active;
        let matches = active.is_some_and(|active| {
            active.lifecycle == PermitLifecycle::Pending
                && active.identity == permit.identity()
                && active.generation == permit.generation
                && active.model_revision == permit.model_revision
                && active.submitted_mono_us == permit.submitted_mono_us
                && active.deadline_mono_us == permit.deadline_mono_us
        });
        if !matches {
            return false;
        }

        self.jobs[permit.job.index()].active = None;
        match release {
            PendingRelease::Discarded => {
                self.metrics.handoff_discarded_total =
                    self.metrics.handoff_discarded_total.saturating_add(1);
            }
            PendingRelease::ClaimExpired => {
                self.metrics.timed_out_total = self.metrics.timed_out_total.saturating_add(1);
                self.metrics.expired_active_total =
                    self.metrics.expired_active_total.saturating_add(1);
            }
        }
        true
    }

    fn refresh_in_flight_metric(&mut self) {
        self.metrics.in_flight_jobs = self
            .jobs
            .iter()
            .filter(|state| state.active.is_some())
            .count() as u64;
    }

    fn expire_stale_active(
        &mut self,
        current: SnapshotIdentity,
        current_model_revisions: &[u64; MAX_JOBS],
    ) {
        for (index, state) in self.jobs.iter_mut().enumerate() {
            let expired = state.active.is_some_and(|active| {
                active.identity.snapshot_id.daemon_epoch != current.snapshot_id.daemon_epoch
                    || active.identity.workload_id != current.workload_id
                    || active.identity.capability_revision != current.capability_revision
                    || active.identity.thermal_power_revision != current.thermal_power_revision
                    || active.identity.process_identity_revision
                        != current.process_identity_revision
                    || current
                        .snapshot_id
                        .sequence
                        .saturating_sub(active.identity.snapshot_id.sequence)
                        > 2
                    || active.model_revision != current_model_revisions[index]
            });
            if expired {
                state.active = None;
                self.metrics.timed_out_total = self.metrics.timed_out_total.saturating_add(1);
                self.metrics.expired_active_total =
                    self.metrics.expired_active_total.saturating_add(1);
            }
        }
    }

    fn rejected_plan(
        &mut self,
        level: SchedulerLevel,
        budget_us: u64,
        started: Instant,
    ) -> SchedulerPlan {
        let selection_latency_us = started.elapsed().as_micros() as u64;
        let in_flight_jobs = self
            .jobs
            .iter()
            .filter(|state| state.active.is_some())
            .count();
        self.metrics.eligible_jobs = 0;
        self.metrics.selected_jobs = 0;
        self.metrics.in_flight_jobs = in_flight_jobs as u64;
        self.metrics.selection_latency_us = selection_latency_us;
        self.metrics.max_selection_latency_us = self
            .metrics
            .max_selection_latency_us
            .max(selection_latency_us);
        SchedulerPlan {
            level,
            budget_us,
            in_flight_jobs,
            selection_latency_us,
            ..SchedulerPlan::default()
        }
    }

    pub fn observe_legacy_run(
        &mut self,
        job: JobId,
        snapshot_id: SnapshotId,
        elapsed_us: u32,
        succeeded: bool,
    ) {
        self.update_cost(job, elapsed_us);
        if succeeded {
            self.jobs[job.index()].last_success_sequence = snapshot_id.sequence;
        }
    }

    fn cost_for(&self, job: JobId, override_cost: Option<f64>) -> (u64, bool) {
        let state = self.jobs[job.index()];
        let descriptor = job.descriptor();
        if let Some(cost) = override_cost {
            if !cost.is_finite() || cost <= 0.0 {
                return (MAX_JOB_SLICE_US, true);
            }
            let observed = cost.round() as u64;
            let old_ewma = state.ewma_us.max(MIN_COST_ESTIMATE_US);
            let ewma = ((7 * old_ewma).saturating_add(observed)) / 8;
            return (
                descriptor
                    .static_floor_us
                    .max(ewma)
                    .max(observed)
                    .clamp(MIN_COST_ESTIMATE_US, MAX_JOB_SLICE_US),
                false,
            );
        }
        (
            state
                .last_observed_us
                .max(state.ewma_us)
                .max(descriptor.static_floor_us)
                .clamp(MIN_COST_ESTIMATE_US, MAX_JOB_SLICE_US),
            false,
        )
    }

    fn update_cost(&mut self, job: JobId, elapsed_us: u32) {
        let observed = sanitize_elapsed(elapsed_us);
        let state = &mut self.jobs[job.index()];
        let old_ewma = state
            .ewma_us
            .max(job.descriptor().static_floor_us)
            .max(MIN_COST_ESTIMATE_US);
        state.ewma_us = ((7 * old_ewma).saturating_add(observed)) / 8;
        state.ewma_us = state.ewma_us.clamp(MIN_COST_ESTIMATE_US, MAX_JOB_SLICE_US);
        state.last_observed_us = observed;
    }
}

fn freshness_q(elapsed_us: u64, target_max_interval_us: u64) -> u64 {
    if target_max_interval_us == 0 {
        return Q_MAX;
    }
    elapsed_us
        .saturating_mul(Q_MAX)
        .checked_div(target_max_interval_us)
        .unwrap_or(Q_MAX)
        .min(Q_MAX)
}

fn sanitize_signal(signal: f64) -> u64 {
    if !signal.is_finite() {
        return 0;
    }
    signal.round().clamp(0.0, Q_MAX as f64) as u64
}

fn sanitize_elapsed(elapsed_us: u32) -> u64 {
    if elapsed_us == 0 {
        MAX_JOB_SLICE_US
    } else {
        u64::from(elapsed_us).clamp(MIN_COST_ESTIMATE_US, MAX_JOB_SLICE_US)
    }
}

fn rsi_budget_scale(family: ImprovementFamily, scale: f64) -> f64 {
    if family == ImprovementFamily::OptionalCadence {
        scale
    } else {
        1.0
    }
}

fn rsi_inflates_job(family: ImprovementFamily, job: JobId) -> bool {
    match family {
        ImprovementFamily::OptionalCadence => false,
        ImprovementFamily::ExplorationRate => {
            matches!(
                job,
                JobId::GpuImagination | JobId::PeriodicLearningMaintenance
            )
        }
        ImprovementFamily::ComputeRouting => {
            matches!(job, JobId::HardwarePrediction | JobId::GpuImagination)
        }
        ImprovementFamily::ReasoningBudget => matches!(
            job,
            JobId::SurvivalSimulation
                | JobId::ReflexReasoningRefresh
                | JobId::WorldModelRefresh
                | JobId::PlannerAdviceRefresh
        ),
    }
}

fn rsi_inflated_cost_us(family: ImprovementFamily, job: JobId, scale: f64, cost_us: u64) -> u64 {
    if scale >= 0.999 || !rsi_inflates_job(family, job) {
        return cost_us;
    }
    let scale_q = ((scale * 10_000.0).round() as u64).clamp(5_000, 10_000);
    cost_us
        .saturating_mul(10_000)
        .checked_div(scale_q)
        .unwrap_or(cost_us)
        .clamp(MIN_COST_ESTIMATE_US, MAX_JOB_SLICE_US)
}

const fn checked_next_generation(current: u64) -> Option<u64> {
    current.checked_add(1)
}

fn compare_candidates(left: &Candidate, right: &Candidate) -> Ordering {
    right
        .score_q
        .cmp(&left.score_q)
        .then_with(|| right.freshness_q.cmp(&left.freshness_q))
        .then_with(|| left.oldest_success.cmp(&right.oldest_success))
        .then_with(|| left.job.cmp(&right.job))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::cycle_snapshot::{CycleContextSnapshot, SnapshotId};

    fn fixture_snapshot(sequence: u64) -> CycleContextSnapshot {
        CycleContextSnapshot::new(SnapshotId::new(7, sequence), 11, 13, 17).with_cut_times(
            sequence.saturating_mul(100_000),
            sequence.saturating_mul(100_000).saturating_add(100),
        )
    }

    #[test]
    fn checked_generation_rejects_overflow() {
        assert_eq!(checked_next_generation(0), Some(1));
        assert_eq!(checked_next_generation(u64::MAX - 1), Some(u64::MAX));
        assert_eq!(checked_next_generation(u64::MAX), None);
    }

    #[test]
    fn executable_plan_exposes_one_bounded_claimable_handoff() {
        let mut scheduler = ValueScheduler::new(SchedulerPhase::Active);
        let plan = scheduler.plan(&fixture_snapshot(1), SchedulerInputs::nominal_all_due());

        let batch = SchedulerHandoffBatch::from_plan(&plan).expect("active handoff");
        assert!(!batch.is_empty());
        assert!(batch.len() <= MAX_IN_FLIGHT_OPTIONAL);
        assert!(batch.permits().iter().all(|permit| permit.should_execute));

        let claimed = scheduler
            .claim_handoff(batch, plan.permits[0].submitted_mono_us.saturating_add(1))
            .expect("claimed handoff");
        assert_eq!(claimed.len(), plan.permits.len());
        assert!(scheduler.metrics().in_flight_jobs <= MAX_IN_FLIGHT_OPTIONAL as u64);
    }

    #[test]
    fn cancelled_unprepared_permit_does_not_train_cost_or_failure() {
        let mut scheduler = ValueScheduler::new(SchedulerPhase::Active);
        let plan = scheduler.plan(&fixture_snapshot(1), SchedulerInputs::nominal_all_due());
        let batch = SchedulerHandoffBatch::from_plan(&plan).unwrap();
        let claimed = scheduler
            .claim_handoff(batch, plan.permits[0].submitted_mono_us + 1)
            .unwrap();
        let p = &claimed.permits()[0];
        let before = scheduler.jobs[p.job.index()];
        let completion = JobCompletion::from_permit(
            p,
            p.submitted_mono_us + 2,
            0,
            JobCompletionStatus::Cancelled,
        );
        assert_eq!(
            scheduler.complete(completion),
            CompletionDisposition::Accepted
        );
        let after = scheduler.jobs[p.job.index()];
        assert_eq!(
            (
                before.ewma_us,
                before.last_observed_us,
                before.last_success_sequence
            ),
            (
                after.ewma_us,
                after.last_observed_us,
                after.last_success_sequence
            )
        );
        assert_eq!(scheduler.metrics().cancelled_total, 1);
        assert_eq!(scheduler.metrics().failed_total, 0);
    }

    #[test]
    fn shadow_plan_never_exposes_a_handoff() {
        let mut scheduler = ValueScheduler::new(SchedulerPhase::Shadow);
        let plan = scheduler.plan(&fixture_snapshot(1), SchedulerInputs::nominal_all_due());

        assert!(!plan.should_execute);
        assert!(SchedulerHandoffBatch::from_plan(&plan).is_none());
        assert_eq!(scheduler.metrics().in_flight_jobs, 0);
    }

    #[test]
    fn discarding_an_unclaimed_handoff_releases_every_pending_permit() {
        let mut scheduler = ValueScheduler::new(SchedulerPhase::Active);
        let plan = scheduler.plan(&fixture_snapshot(1), SchedulerInputs::nominal_all_due());
        let batch = SchedulerHandoffBatch::from_plan(&plan).expect("active handoff");
        let selected = batch.len();

        assert_eq!(scheduler.discard_handoff(batch), selected);
        let next = scheduler.plan(&fixture_snapshot(2), SchedulerInputs::nominal_all_due());

        assert!(!next.permits.is_empty());
        assert!(next.in_flight_jobs <= MAX_IN_FLIGHT_OPTIONAL);
        assert_eq!(scheduler.metrics().handoff_discarded_total, selected as u64);
        assert_eq!(scheduler.metrics().completed_total, 0);
        assert_eq!(scheduler.metrics().cancelled_total, 0);
    }

    #[test]
    fn claiming_after_deadline_rejects_and_releases_the_permit() {
        let mut scheduler = ValueScheduler::new(SchedulerPhase::Active);
        let plan = scheduler.plan(
            &fixture_snapshot(1),
            SchedulerInputs::with_due_jobs(SchedulerLevel::Nominal, &[JobId::TelemetryFlush]),
        );
        let deadline = plan.permits[0].deadline_mono_us;
        let batch = SchedulerHandoffBatch::from_plan(&plan).expect("active handoff");

        assert!(scheduler
            .claim_handoff(batch, deadline.saturating_add(1))
            .is_none());
        assert_eq!(scheduler.metrics().in_flight_jobs, 0);
        assert_eq!(scheduler.metrics().timed_out_total, 1);
        assert_eq!(scheduler.metrics().completed_total, 0);
    }

    #[test]
    fn survival_planning_reservation_is_not_a_rebased_expired_executable_permit() {
        let mut scheduler = ValueScheduler::new(SchedulerPhase::Active);
        let plan = scheduler.plan(
            &fixture_snapshot(1),
            SchedulerInputs::with_due_jobs(SchedulerLevel::Nominal, &[JobId::SurvivalSimulation]),
        );
        let (reservation, immediate) = SchedulerHandoffBatch::from_plan(&plan)
            .unwrap()
            .partition_deferred_survival();
        assert!(immediate.is_none());
        let reserved = reservation.unwrap();
        assert_eq!(reserved.predicted_us, plan.predicted_us);
        let old_deadline = reserved.deadline_mono_us;
        let claim_at = old_deadline + 100_000;
        let issued = scheduler
            .issue_deferred_survival(
                reserved.clone(),
                claim_at,
                reserved.identity(),
                reserved.model_revision,
                true,
            )
            .expect("same-cycle reserved cost, newly issued deadline");
        assert_eq!(issued.submitted_mono_us, claim_at);
        assert_eq!(issued.deadline_mono_us, claim_at + reserved.predicted_us);
        assert_ne!(issued.generation, reserved.generation);
        assert_eq!(issued.predicted_us, reserved.predicted_us);
        assert_eq!(
            scheduler.complete(JobCompletion::from_permit(
                &reserved,
                reserved.deadline_mono_us,
                1,
                JobCompletionStatus::Succeeded,
            )),
            CompletionDisposition::Stale,
            "the unissued provisional reservation can never ACK a worker"
        );
        assert!(scheduler
            .issue_deferred_survival(
                reserved,
                claim_at + 1,
                issued.identity(),
                issued.model_revision,
                true
            )
            .is_none());
        assert_eq!(
            scheduler.complete(JobCompletion::from_permit(
                &issued,
                issued.submitted_mono_us + 1,
                1,
                JobCompletionStatus::Succeeded,
            )),
            CompletionDisposition::Accepted
        );
        assert_eq!(scheduler.metrics().in_flight_jobs, 0);
        assert_eq!(scheduler.metrics().success_total, 1);
    }

    #[test]
    fn survival_reserved_budget_rejects_foreign_epoch_model_protection_and_replay() {
        for case in 0..5 {
            let mut scheduler = ValueScheduler::new(SchedulerPhase::Active);
            let plan = scheduler.plan(
                &fixture_snapshot(1),
                SchedulerInputs::with_due_jobs(
                    SchedulerLevel::Nominal,
                    &[JobId::SurvivalSimulation],
                ),
            );
            let reserved = plan.permits[0].clone();
            let mut identity = reserved.identity();
            let mut generation = reserved.model_revision;
            let safe = case != 2;
            if case == 0 {
                identity.snapshot_id.daemon_epoch += 1;
            }
            if case == 1 {
                generation += 1;
            }
            if case == 3 {
                identity.workload_id += 1;
            }
            if case == 4 {
                identity.process_identity_revision += 1;
            }
            assert!(scheduler
                .issue_deferred_survival(reserved.clone(), 100_000, identity, generation, safe)
                .is_none());
            assert_eq!(scheduler.metrics().in_flight_jobs, 0);
            assert!(!scheduler.discard_deferred_survival(reserved));
        }
    }

    #[test]
    fn survival_reserved_insufficient_budget_does_not_create_running_work() {
        let mut scheduler = ValueScheduler::new(SchedulerPhase::Active);
        let plan = scheduler.plan(
            &fixture_snapshot(1),
            SchedulerInputs::with_due_jobs(SchedulerLevel::Nominal, &[JobId::SurvivalSimulation]),
        );
        let reserved = plan.permits[0].clone();
        // A mutated request cannot inflate the budget originally allocated.
        let mut forged = reserved.clone();
        forged.predicted_us = scheduler.metrics().budget_us.saturating_add(1);
        assert!(scheduler
            .issue_deferred_survival(
                forged,
                100_000,
                reserved.identity(),
                reserved.model_revision,
                true,
            )
            .is_none());
        assert_eq!(scheduler.metrics().in_flight_jobs, 0);
    }

    fn predicted(plan: &SchedulerPlan, job: JobId) -> Option<u64> {
        plan.permits
            .iter()
            .find(|permit| permit.job == job)
            .map(|permit| permit.predicted_us)
    }

    #[test]
    fn optional_cadence_shrinks_the_global_budget() {
        let mut scheduler = ValueScheduler::new(SchedulerPhase::Active);
        let mut inputs = SchedulerInputs::with_due_jobs(
            SchedulerLevel::Nominal,
            &[JobId::GpuImagination, JobId::TelemetryFlush],
        );
        inputs.rsi_optional_budget_scale = 0.50;
        inputs.rsi_family = ImprovementFamily::OptionalCadence;
        let plan = scheduler.plan(&fixture_snapshot(1), inputs);
        assert_eq!(plan.budget_us, NOMINAL_BUDGET_US / 2);
    }

    #[test]
    fn exploration_overlay_inflates_gpu_cost_without_shrinking_budget() {
        let mut baseline = ValueScheduler::new(SchedulerPhase::Active);
        let jobs = [JobId::GpuImagination, JobId::TelemetryFlush];
        let plan_base = baseline.plan(
            &fixture_snapshot(1),
            SchedulerInputs::with_due_jobs(SchedulerLevel::Nominal, &jobs),
        );
        let mut overlay = ValueScheduler::new(SchedulerPhase::Active);
        let mut inputs = SchedulerInputs::with_due_jobs(SchedulerLevel::Nominal, &jobs);
        inputs.rsi_optional_budget_scale = 0.50;
        inputs.rsi_family = ImprovementFamily::ExplorationRate;
        let plan_overlay = overlay.plan(&fixture_snapshot(1), inputs);

        assert_eq!(plan_overlay.budget_us, NOMINAL_BUDGET_US);
        let gpu_base = predicted(&plan_base, JobId::GpuImagination).expect("gpu selected");
        let gpu_overlay = predicted(&plan_overlay, JobId::GpuImagination).expect("gpu selected");
        let telemetry_base = predicted(&plan_base, JobId::TelemetryFlush).expect("telemetry");
        let telemetry_overlay = predicted(&plan_overlay, JobId::TelemetryFlush).expect("telemetry");
        assert_eq!(gpu_overlay, gpu_base.saturating_mul(2));
        assert_eq!(telemetry_overlay, telemetry_base);
    }

    #[test]
    fn reasoning_overlay_does_not_inflate_telemetry() {
        assert!(!rsi_inflates_job(
            ImprovementFamily::ReasoningBudget,
            JobId::TelemetryFlush
        ));
        assert!(!rsi_inflates_job(
            ImprovementFamily::ReasoningBudget,
            JobId::PageReclaimRefresh
        ));
        assert!(rsi_inflates_job(
            ImprovementFamily::ReasoningBudget,
            JobId::SurvivalSimulation
        ));
        assert!(rsi_inflates_job(
            ImprovementFamily::ComputeRouting,
            JobId::HardwarePrediction
        ));
    }
}

use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use apollo_engine::engine::continuity::{ContinuityBudget, ContinuityState};
use apollo_engine::engine::cycle_snapshot::{CycleContextSnapshot, SnapshotId, SourceObservation};
use apollo_engine::engine::event_mesh::{EventEnvelope, EventMesh, EventSource, LifecycleEvent};
use apollo_engine::engine::network_flow::NetworkWorldObservation;
use apollo_engine::engine::value_scheduler::{
    CompletionDisposition, JobCompletion, JobCompletionStatus, JobId, JobPermit,
    SchedulerHandoffBatch, SchedulerInputs, SchedulerLevel, SchedulerPhase, ValueScheduler,
    MAX_JOBS,
};
use apollo_engine::engine::webflow_controller::WebWorldObservation;
use apollo_engine::engine::webflow_types::WebFlowEvent;
use apollo_engine::engine::world_state::{
    FeatureStore, WorldIdentity, WorldStatePublisher, WorldStateSnapshot,
};

use crate::adaptive_overhead::OverheadLevel;
use crate::survival_evolution_tick::SurvivalPrearmAdvice;

const SHADOW_CYCLES_REQUIRED: u64 = 500;
const SURVIVAL_SIMULATION_MAX_PRESSURE: f64 = 0.70;

/// Why one control sample was refused, as a single closed reason. The health
/// gate and the operator-facing blocker used to be derived twice, with
/// different precedence and different sets: the blocker could not express
/// `kill_switch` or `sleeping` at all, so a sample refused for either reported
/// an empty blocker and the reason was unobservable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SampleHealth {
    Healthy,
    PressureStale,
    ThermalUnavailable,
    ProfileMismatch,
    CycleP95,
    SelectionLatency,
    KillSwitch,
    Sleeping,
}

/// The one place the health gate is evaluated. Precedence is deliberate:
/// operator-controlled states (kill switch, sleep) outrank sensor gaps, so a
/// paused or sleeping daemon never reports a misleading sensor fault.
#[allow(clippy::too_many_arguments)]
fn classify_sample(
    pressure_present: bool,
    thermal_present: bool,
    profile_matches: bool,
    p95_cycle_ms: f64,
    selection_latency_us: u64,
    kill_switch: bool,
    sleeping: bool,
) -> SampleHealth {
    if kill_switch {
        SampleHealth::KillSwitch
    } else if sleeping {
        SampleHealth::Sleeping
    } else if !profile_matches {
        SampleHealth::ProfileMismatch
    } else if !pressure_present {
        SampleHealth::PressureStale
    } else if !thermal_present {
        SampleHealth::ThermalUnavailable
    } else if !p95_cycle_ms.is_finite() || p95_cycle_ms >= 75.0 {
        SampleHealth::CycleP95
    } else if selection_latency_us > 1_000 {
        SampleHealth::SelectionLatency
    } else {
        SampleHealth::Healthy
    }
}

fn unhealthy_slot(health: SampleHealth) -> Option<usize> {
    match health {
        SampleHealth::Healthy => None,
        SampleHealth::PressureStale => Some(0),
        SampleHealth::ThermalUnavailable => Some(1),
        SampleHealth::ProfileMismatch => Some(2),
        SampleHealth::CycleP95 => Some(3),
        SampleHealth::SelectionLatency => Some(4),
        SampleHealth::KillSwitch => Some(5),
        SampleHealth::Sleeping => Some(6),
    }
}

impl SampleHealth {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Healthy => "",
            Self::PressureStale => "pressure-stale",
            Self::ThermalUnavailable => "thermal-unavailable",
            Self::ProfileMismatch => "profile-mismatch",
            Self::CycleP95 => "cycle-p95",
            Self::SelectionLatency => "selection-latency",
            Self::KillSwitch => "kill-switch",
            Self::Sleeping => "sleeping",
        }
    }

    pub fn is_healthy(self) -> bool {
        matches!(self, Self::Healthy)
    }
}

#[derive(Debug, Clone)]
pub struct ValueSchedulerTickInput<'a> {
    pub cycle: u64,
    pub overhead_level: OverheadLevel,
    pub allow_speculation: bool,
    pub continuity_budget: ContinuityBudget,
    pub holt_cadence: u64,
    pub page_reclaim_cadence: u64,
    pub pressure: f64,
    pub pressure_age: Duration,
    pub thermal_level: &'a str,
    pub interaction_active: bool,
    pub context_epoch: Option<u64>,
    pub context_visual_q: Option<f64>,
    pub context_interaction_q: Option<f64>,
    pub context_audio_active: Option<bool>,
    pub context_permissions_bits: u16,
    pub workload: &'a str,
    pub capability_revision: u64,
    pub kill_switch: bool,
    pub sleeping: bool,
    pub profile_matches: bool,
    pub p95_cycle_ms: f64,
    pub holt_cost_ms: f64,
    pub page_reclaim_cost_ms: f64,
    /// True only while the Survival engine has one closed, local episode that
    /// has not yet been sent to an optional simulation worker.
    pub survival_simulation_pending: bool,
    /// Worker estimate supplied by the Survival adapter. Invalid or absent
    /// estimates fall back to the job descriptor's bounded static floor.
    pub survival_simulation_cost_ms: f64,
    /// One-cycle advisory emitted by Survival on the preceding daemon cycle.
    /// It is validated only after this tick has published its current world.
    pub survival_prearm_advice: Option<&'a SurvivalPrearmAdvice>,
    /// Current Survival invalidation generation. A prior-cycle advisory must
    /// match it exactly; world identity alone is not authority after reset.
    pub survival_prearm_generation: u64,
    pub webflow_events: &'a [WebFlowEvent],
    pub webflow_observation: Option<WebWorldObservation>,
    pub network_observation: Option<NetworkWorldObservation>,
    pub rsi_optional_budget_scale: f64,
    pub rsi_family: apollo_engine::engine::self_improvement_foundry::ImprovementFamily,
}

#[derive(Debug, Clone, Default)]
pub struct ValueSchedulerTickMetrics {
    pub phase: String,
    pub blocker: String,
    pub valid_cycles: u64,
    pub shadow_cycles_required: u64,
    pub snapshot_epoch: u64,
    pub snapshot_revision: u64,
    pub registered_jobs: u64,
    pub eligible_jobs: u64,
    pub selected_jobs: u64,
    pub selected_total: u64,
    pub budget_us: u64,
    pub predicted_us: u64,
    pub selection_latency_us: u64,
    pub max_selection_latency_us: u64,
    pub budget_skips_total: u64,
    pub capacity_skips_total: u64,
    pub invalid_samples_total: u64,
    /// Breakdown of `invalid_samples_total`, which previously conflated an
    /// unhealthy control sample with three distinct world-publication faults.
    pub invalid_unhealthy_total: u64,
    pub invalid_sequence_total: u64,
    pub invalid_features_total: u64,
    pub invalid_publication_total: u64,
    /// Breakdown of `invalid_unhealthy_total` by the exact gate that refused
    /// the sample. Sums to `invalid_unhealthy_total` by construction.
    pub unhealthy_pressure_total: u64,
    pub unhealthy_thermal_total: u64,
    pub unhealthy_profile_total: u64,
    pub unhealthy_p95_total: u64,
    pub unhealthy_latency_total: u64,
    pub unhealthy_kill_switch_total: u64,
    pub unhealthy_sleeping_total: u64,
    pub survival_prearm_would_apply_total: u64,
    pub survival_prearm_applied_total: u64,
    pub survival_prearm_rejected_total: u64,
    pub survival_prearm_would_apply: u64,
    pub survival_prearm_applied: u64,
    pub survival_prearm_rejected: u64,
    pub survival_prearm_advice: Option<SurvivalPrearmAdvice>,
    pub world_snapshot: Option<Arc<WorldStateSnapshot>>,
}

pub struct ValueSchedulerRuntime {
    world_publisher: WorldStatePublisher,
    event_mesh: EventMesh,
    scheduler: ValueScheduler,
    started_at: Instant,
    valid_cycles: u64,
    invalid_samples_total: u64,
    invalid_unhealthy_total: u64,
    invalid_sequence_total: u64,
    invalid_features_total: u64,
    invalid_publication_total: u64,
    unhealthy_reasons: [u64; 7],
    last_workload_id: u64,
    process_revision: u64,
    last_thermal_q: Option<u16>,
    thermal_revision: u64,
    session_revision: u64,
    context_capability_revision: u64,
    last_context_epoch: Option<u64>,
    last_context_permissions_bits: u16,
    last_sleeping: bool,
    webflow_source_sequence: u64,
    handoff_connected: bool,
    handoff_jobs: [bool; MAX_JOBS],
    pending_handoff: Option<SchedulerHandoffBatch>,
    survival_prearm_would_apply_total: u64,
    survival_prearm_applied_total: u64,
    survival_prearm_rejected_total: u64,
}

impl ValueSchedulerRuntime {
    pub fn new(capability_revision: u64) -> Self {
        let epoch = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos() as u64)
            .unwrap_or(1)
            ^ u64::from(std::process::id());
        Self::with_epoch_and_capability(epoch.max(1), capability_revision.max(1))
    }

    fn with_epoch(epoch: u64) -> Self {
        Self::with_epoch_and_capability(epoch, 1)
    }

    fn with_epoch_and_capability(epoch: u64, capability_revision: u64) -> Self {
        let initial = WorldStateSnapshot::new(
            WorldIdentity {
                daemon_epoch: epoch,
                revision: 1,
                capability_revision,
                thermal_revision: 1,
                process_revision: 1,
                session_revision: 1,
                ..WorldIdentity::default()
            },
            0,
            FeatureStore::try_new(1, Vec::new()).expect("empty bootstrap feature store"),
        )
        .expect("bootstrap world identity");
        Self {
            world_publisher: WorldStatePublisher::new(initial),
            event_mesh: EventMesh::new(epoch),
            scheduler: ValueScheduler::new(SchedulerPhase::Shadow),
            started_at: Instant::now(),
            valid_cycles: 0,
            invalid_samples_total: 0,
            invalid_unhealthy_total: 0,
            invalid_sequence_total: 0,
            invalid_features_total: 0,
            invalid_publication_total: 0,
            unhealthy_reasons: [0; 7],
            last_workload_id: 0,
            process_revision: 1,
            last_thermal_q: None,
            thermal_revision: 1,
            session_revision: 1,
            context_capability_revision: 1,
            last_context_epoch: None,
            last_context_permissions_bits: 0,
            last_sleeping: false,
            webflow_source_sequence: 0,
            handoff_connected: false,
            handoff_jobs: [false; MAX_JOBS],
            pending_handoff: None,
            survival_prearm_would_apply_total: 0,
            survival_prearm_applied_total: 0,
            survival_prearm_rejected_total: 0,
        }
    }

    /// Enables active scheduling only when the daemon also consumes the
    /// handoff returned by `take_handoff` and sends terminal acknowledgements.
    pub fn connect_handoff(&mut self) {
        self.handoff_connected = true;
        self.handoff_jobs.fill(true);
    }

    /// Connects only jobs that have a real daemon consumer. Unsupported jobs
    /// remain observable through registration metrics but never receive a
    /// permit that would have to be acknowledged without doing useful work.
    pub fn connect_handoff_jobs(&mut self, jobs: &[JobId]) {
        self.handoff_jobs.fill(false);
        for &job in jobs.iter().take(MAX_JOBS) {
            self.handoff_jobs[job.index()] = true;
        }
        self.handoff_connected = self.handoff_jobs.iter().any(|connected| *connected);
    }

    pub fn take_handoff(&mut self) -> Option<SchedulerHandoffBatch> {
        let batch = self.pending_handoff.take()?;
        let claimed_mono_us = self.started_at.elapsed().as_micros() as u64;
        self.scheduler.claim_handoff(batch, claimed_mono_us)
    }

    pub fn acknowledge(
        &mut self,
        permit: &JobPermit,
        elapsed_us: u32,
        status: JobCompletionStatus,
    ) -> CompletionDisposition {
        let completion = JobCompletion::from_permit(
            permit,
            permit
                .submitted_mono_us
                .saturating_add(u64::from(elapsed_us)),
            elapsed_us,
            status,
        );
        self.scheduler.complete(completion)
    }

    pub fn tick(&mut self, input: ValueSchedulerTickInput<'_>) -> ValueSchedulerTickMetrics {
        if let Some(unclaimed) = self.pending_handoff.take() {
            self.scheduler.discard_handoff(unclaimed);
        }
        let cut_started_us = self.started_at.elapsed().as_micros() as u64;
        let pressure_q = finite_unit_q(input.pressure);
        let pressure = match pressure_q {
            Some(value) if input.pressure_age <= Duration::from_secs(10) => {
                SourceObservation::fresh(
                    value,
                    1,
                    input.cycle,
                    input.pressure_age.as_micros() as u64,
                )
            }
            Some(value) => SourceObservation::stale(
                Some(value),
                1,
                input.cycle,
                input.pressure_age.as_micros() as u64,
            ),
            None => SourceObservation::invalid(1, input.cycle),
        };
        let thermal_q = thermal_q(input.thermal_level);
        let thermal = thermal_q.map_or_else(
            || SourceObservation::unavailable(1, input.cycle),
            |value| SourceObservation::fresh(value, 1, input.cycle, 0),
        );
        let interaction = SourceObservation::fresh(
            if input.interaction_active { 10_000 } else { 0 },
            1,
            input.cycle,
            0,
        );
        let cut_completed_us = self.started_at.elapsed().as_micros() as u64;
        let workload_id = stable_hash(input.workload);
        if self.last_workload_id != 0 && self.last_workload_id != workload_id {
            self.process_revision = self.process_revision.saturating_add(1);
        }
        self.last_workload_id = workload_id;
        if self.last_thermal_q != thermal_q {
            self.thermal_revision = self.thermal_revision.saturating_add(1);
            self.last_thermal_q = thermal_q;
        }
        if self.last_context_epoch != input.context_epoch {
            self.session_revision = self.session_revision.saturating_add(1);
            self.last_context_epoch = input.context_epoch;
        }
        if self.last_context_permissions_bits != input.context_permissions_bits {
            self.context_capability_revision = self.context_capability_revision.saturating_add(1);
            self.last_context_permissions_bits = input.context_permissions_bits;
        }
        let capability_revision = input
            .capability_revision
            .max(1)
            .saturating_mul(1_000_000)
            .saturating_add(self.context_capability_revision);

        self.ingest_cycle_events(
            input.cycle,
            cut_completed_us,
            pressure_q,
            thermal_q,
            input.interaction_active,
            input.context_visual_q,
            input.context_audio_active,
            input.sleeping,
        );
        self.ingest_webflow_events(
            cut_completed_us,
            input.webflow_events,
            input.webflow_observation,
        );
        if let Some(network) = input.network_observation {
            let traffic_q =
                (network.traffic_bps as f64 / (8.0 * 1024.0 * 1024.0)).clamp(0.0, 1.0) as f32;
            if let Ok(event) = EventEnvelope::scalar(
                self.world_publisher.latest().identity.daemon_epoch,
                EventSource::Network,
                1,
                input.cycle,
                cut_completed_us.saturating_add(129),
                network.confidence_q,
                traffic_q,
            ) {
                let _ = self.event_mesh.ingest(event);
            }
        }
        let drained = self.event_mesh.drain(self.event_mesh.capacity());
        let event_watermark = drained.last().map_or_else(
            || self.world_publisher.latest().event_watermark,
            |event| event.ingest_sequence,
        );
        let current = self.world_publisher.latest();
        let Some(world_revision) = current.identity.revision.checked_add(1) else {
            self.invalid_samples_total = self.invalid_samples_total.saturating_add(1);
            self.invalid_sequence_total = self.invalid_sequence_total.saturating_add(1);
            return self.rejected_metrics("snapshot-sequence-exhausted");
        };
        let features = match FeatureStore::try_new(
            1,
            world_features(
                pressure_q,
                thermal_q,
                input.interaction_active,
                input.context_visual_q,
                input.context_interaction_q,
                input.context_audio_active,
                input.p95_cycle_ms,
                input.allow_speculation,
                input.overhead_level,
                input.webflow_observation,
                input.network_observation,
            ),
        ) {
            Ok(features) => features,
            Err(_) => {
                self.invalid_samples_total = self.invalid_samples_total.saturating_add(1);
                self.invalid_features_total = self.invalid_features_total.saturating_add(1);
                return self.rejected_metrics("invalid-feature-vector");
            }
        };
        let world = match WorldStateSnapshot::new(
            WorldIdentity {
                daemon_epoch: current.identity.daemon_epoch,
                revision: world_revision,
                workload_id,
                capability_revision,
                thermal_revision: self.thermal_revision,
                process_revision: self.process_revision,
                session_revision: self.session_revision,
                kill_switch: input.kill_switch,
                sleeping: input.sleeping,
            },
            event_watermark,
            features,
        )
        .map(|snapshot| {
            snapshot
                .with_web(input.webflow_observation)
                .with_network(input.network_observation)
        })
        .and_then(|snapshot| {
            self.world_publisher
                .publish(snapshot)
                .map_err(|_| "world publication failed")
        }) {
            Ok(world) => world,
            Err(_) => {
                self.invalid_samples_total = self.invalid_samples_total.saturating_add(1);
                self.invalid_publication_total = self.invalid_publication_total.saturating_add(1);
                return self.rejected_metrics("snapshot-publication-failed");
            }
        };

        let mut snapshot = CycleContextSnapshot::new(
            SnapshotId::new(world.identity.daemon_epoch, world.identity.revision),
            world.identity.workload_id,
            world.identity.capability_revision,
            world.identity.thermal_revision,
        )
        .with_cut_times(cut_started_us, cut_completed_us)
        .with_pressure(pressure)
        .with_thermal(thermal)
        .with_interaction(interaction);
        snapshot.cycle = input.cycle;
        snapshot.process_identity_revision = world.identity.process_revision;
        snapshot.kill_switch = input.kill_switch;
        snapshot.sleeping = input.sleeping;

        let activation_sample_valid = snapshot.pressure_q().is_some()
            && snapshot.thermal_q().is_some()
            && input.profile_matches
            && input.p95_cycle_ms.is_finite()
            && input.p95_cycle_ms < 75.0
            && !input.kill_switch
            && !input.sleeping;
        self.scheduler.set_phase(
            if self.handoff_connected
                && self.valid_cycles >= SHADOW_CYCLES_REQUIRED
                && activation_sample_valid
            {
                SchedulerPhase::Active
            } else {
                SchedulerPhase::Shadow
            },
        );

        let mut survival_prearm_would_apply = 0;
        let mut survival_prearm_applied = 0;
        let mut survival_prearm_rejected = 0;
        let accepted_survival_advice = match input.survival_prearm_advice {
            Some(advice)
                if advice.generation == input.survival_prearm_generation
                    && advice.is_valid_for(world.identity, input.cycle) =>
            {
                Some(advice.clone())
            }
            Some(_) => {
                self.survival_prearm_rejected_total =
                    self.survival_prearm_rejected_total.saturating_add(1);
                survival_prearm_rejected = 1;
                None
            }
            None => None,
        };

        let mut scheduler_inputs = SchedulerInputs::default();
        scheduler_inputs.level = map_level(input.overhead_level);
        scheduler_inputs.kill_switch = input.kill_switch;
        scheduler_inputs.sleeping = input.sleeping;
        scheduler_inputs.rsi_optional_budget_scale = if input.rsi_optional_budget_scale.is_finite()
        {
            input.rsi_optional_budget_scale.clamp(0.50, 1.0)
        } else {
            1.0
        };
        scheduler_inputs.rsi_family = input.rsi_family;
        set_due_jobs(&mut scheduler_inputs, &input);
        apply_continuity_restrictions(&mut scheduler_inputs, &input.continuity_budget);
        if let Some(advice) = accepted_survival_advice.as_ref() {
            if self.scheduler.phase() == SchedulerPhase::Shadow {
                self.survival_prearm_would_apply_total =
                    self.survival_prearm_would_apply_total.saturating_add(1);
                survival_prearm_would_apply = 1;
            } else {
                apply_survival_restrictions(&mut scheduler_inputs, advice);
                self.survival_prearm_applied_total =
                    self.survival_prearm_applied_total.saturating_add(1);
                survival_prearm_applied = 1;
            }
        }
        if self.handoff_connected {
            for job in JobId::ALL {
                if !self.handoff_jobs[job.index()] {
                    scheduler_inputs.set_due(job, false);
                }
            }
        }
        set_cost(
            &mut scheduler_inputs,
            JobId::HoltWintersRefresh,
            input.holt_cost_ms,
        );
        set_cost(
            &mut scheduler_inputs,
            JobId::PageReclaimRefresh,
            input.page_reclaim_cost_ms,
        );
        set_cost(
            &mut scheduler_inputs,
            JobId::SurvivalSimulation,
            input.survival_simulation_cost_ms,
        );
        scheduler_inputs.set_signal(
            JobId::GpuImagination,
            if input.allow_speculation { 0.8 } else { 0.0 },
        );
        scheduler_inputs.set_signal(
            JobId::ReflexReasoningRefresh,
            if input.interaction_active { 1.0 } else { 0.4 },
        );
        scheduler_inputs.set_signal(JobId::WorldModelRefresh, input.pressure.clamp(0.0, 1.0));
        scheduler_inputs.set_signal(
            JobId::SurvivalSimulation,
            if survival_simulation_allowed(&input) {
                1.0
            } else {
                0.0
            },
        );

        let plan = self.scheduler.plan(&snapshot, scheduler_inputs);
        let health = classify_sample(
            snapshot.pressure_q().is_some(),
            snapshot.thermal_q().is_some(),
            input.profile_matches,
            input.p95_cycle_ms,
            plan.selection_latency_us,
            input.kill_switch,
            input.sleeping,
        );
        let sample_valid = health.is_healthy();
        if sample_valid {
            self.valid_cycles = self.valid_cycles.saturating_add(1);
        } else {
            self.invalid_samples_total = self.invalid_samples_total.saturating_add(1);
            self.invalid_unhealthy_total = self.invalid_unhealthy_total.saturating_add(1);
            if let Some(slot) = unhealthy_slot(health) {
                self.unhealthy_reasons[slot] = self.unhealthy_reasons[slot].saturating_add(1);
            }
        }

        if plan.should_execute && sample_valid {
            self.pending_handoff = SchedulerHandoffBatch::from_plan(&plan);
        } else if plan.should_execute {
            if let Some(rejected) = SchedulerHandoffBatch::from_plan(&plan) {
                self.scheduler.discard_handoff(rejected);
            }
            self.scheduler.set_phase(SchedulerPhase::Shadow);
        }

        // Single source of truth: the blocker now reports the same reason the
        // health gate acted on, including the two it could never express.
        let blocker = if !health.is_healthy() {
            health.as_str()
        } else if self.valid_cycles < SHADOW_CYCLES_REQUIRED {
            "collecting-samples"
        } else if !self.handoff_connected {
            "legacy-bypass"
        } else if self.scheduler.phase() == SchedulerPhase::Shadow {
            "shadow-ready"
        } else {
            ""
        };
        let scheduler_metrics = self.scheduler.metrics();
        ValueSchedulerTickMetrics {
            phase: match self.scheduler.phase() {
                SchedulerPhase::Active => "active",
                SchedulerPhase::Shadow => "shadow",
                SchedulerPhase::Disabled => "disabled",
            }
            .to_string(),
            blocker: blocker.to_string(),
            valid_cycles: self.valid_cycles,
            shadow_cycles_required: SHADOW_CYCLES_REQUIRED,
            snapshot_epoch: world.identity.daemon_epoch,
            snapshot_revision: world.identity.revision,
            registered_jobs: scheduler_metrics.registered_jobs,
            eligible_jobs: scheduler_metrics.eligible_jobs,
            selected_jobs: scheduler_metrics.selected_jobs,
            selected_total: scheduler_metrics.selected_total,
            budget_us: scheduler_metrics.budget_us,
            predicted_us: scheduler_metrics.predicted_us,
            selection_latency_us: scheduler_metrics.selection_latency_us,
            max_selection_latency_us: scheduler_metrics.max_selection_latency_us,
            budget_skips_total: scheduler_metrics.budget_skipped_total,
            capacity_skips_total: scheduler_metrics.capacity_skipped_total,
            invalid_samples_total: self.invalid_samples_total,
            invalid_unhealthy_total: self.invalid_unhealthy_total,
            invalid_sequence_total: self.invalid_sequence_total,
            invalid_features_total: self.invalid_features_total,
            invalid_publication_total: self.invalid_publication_total,
            unhealthy_pressure_total: self.unhealthy_reasons[0],
            unhealthy_thermal_total: self.unhealthy_reasons[1],
            unhealthy_profile_total: self.unhealthy_reasons[2],
            unhealthy_p95_total: self.unhealthy_reasons[3],
            unhealthy_latency_total: self.unhealthy_reasons[4],
            unhealthy_kill_switch_total: self.unhealthy_reasons[5],
            unhealthy_sleeping_total: self.unhealthy_reasons[6],
            survival_prearm_would_apply_total: self.survival_prearm_would_apply_total,
            survival_prearm_applied_total: self.survival_prearm_applied_total,
            survival_prearm_rejected_total: self.survival_prearm_rejected_total,
            survival_prearm_would_apply,
            survival_prearm_applied,
            survival_prearm_rejected,
            survival_prearm_advice: accepted_survival_advice,
            world_snapshot: Some(Arc::clone(&world)),
        }
    }

    fn rejected_metrics(&self, blocker: &str) -> ValueSchedulerTickMetrics {
        ValueSchedulerTickMetrics {
            phase: "shadow".to_string(),
            blocker: blocker.to_string(),
            shadow_cycles_required: SHADOW_CYCLES_REQUIRED,
            invalid_samples_total: self.invalid_samples_total,
            invalid_unhealthy_total: self.invalid_unhealthy_total,
            invalid_sequence_total: self.invalid_sequence_total,
            invalid_features_total: self.invalid_features_total,
            invalid_publication_total: self.invalid_publication_total,
            unhealthy_pressure_total: self.unhealthy_reasons[0],
            unhealthy_thermal_total: self.unhealthy_reasons[1],
            unhealthy_profile_total: self.unhealthy_reasons[2],
            unhealthy_p95_total: self.unhealthy_reasons[3],
            unhealthy_latency_total: self.unhealthy_reasons[4],
            unhealthy_kill_switch_total: self.unhealthy_reasons[5],
            unhealthy_sleeping_total: self.unhealthy_reasons[6],
            survival_prearm_would_apply_total: self.survival_prearm_would_apply_total,
            survival_prearm_applied_total: self.survival_prearm_applied_total,
            survival_prearm_rejected_total: self.survival_prearm_rejected_total,
            ..ValueSchedulerTickMetrics::default()
        }
    }

    fn ingest_cycle_events(
        &mut self,
        cycle: u64,
        monotonic_time_us: u64,
        pressure_q: Option<u16>,
        thermal_q: Option<u16>,
        interaction_active: bool,
        context_visual_q: Option<f64>,
        context_audio_active: Option<bool>,
        sleeping: bool,
    ) {
        let epoch = self.world_publisher.latest().identity.daemon_epoch;
        for (source, value) in [
            (
                EventSource::Pressure,
                pressure_q.map(|value| f32::from(value) / 10_000.0),
            ),
            (
                EventSource::Thermal,
                thermal_q.map(|value| f32::from(value) / 10_000.0),
            ),
            (
                EventSource::VisualActivity,
                Some(
                    context_visual_q
                        .filter(|value| value.is_finite())
                        .unwrap_or(if interaction_active { 1.0 } else { 0.0 })
                        .clamp(0.0, 1.0) as f32,
                ),
            ),
            (
                EventSource::AudioActivity,
                context_audio_active.map(|active| if active { 1.0 } else { 0.0 }),
            ),
        ] {
            if let Some(value) = value {
                if let Ok(event) =
                    EventEnvelope::scalar(epoch, source, 1, cycle, monotonic_time_us, 10_000, value)
                {
                    let _ = self.event_mesh.ingest(event);
                }
            }
        }
        if sleeping != self.last_sleeping {
            let event = EventEnvelope::lifecycle(
                epoch,
                1,
                cycle,
                monotonic_time_us,
                if sleeping {
                    LifecycleEvent::Sleep
                } else {
                    LifecycleEvent::Wake
                },
            );
            let _ = self.event_mesh.ingest(event);
            self.last_sleeping = sleeping;
        }
    }

    fn ingest_webflow_events(
        &mut self,
        monotonic_time_us: u64,
        events: &[WebFlowEvent],
        observation: Option<WebWorldObservation>,
    ) {
        let epoch = self.world_publisher.latest().identity.daemon_epoch;
        for event in events.iter().take(128) {
            let Some(next_sequence) = self.webflow_source_sequence.checked_add(1) else {
                break;
            };
            self.webflow_source_sequence = next_sequence;
            let active_navigations = observation.map_or(0, |web| web.active_navigations);
            if let Ok(envelope) = EventEnvelope::webflow(
                epoch,
                1,
                next_sequence,
                monotonic_time_us.saturating_add(next_sequence % 128),
                event.phase,
                event.source,
                active_navigations,
            ) {
                let _ = self.event_mesh.ingest(envelope);
            }
        }
    }
}

fn world_features(
    pressure_q: Option<u16>,
    thermal_q: Option<u16>,
    interaction_active: bool,
    context_visual_q: Option<f64>,
    context_interaction_q: Option<f64>,
    context_audio_active: Option<bool>,
    p95_cycle_ms: f64,
    allow_speculation: bool,
    overhead_level: OverheadLevel,
    webflow: Option<WebWorldObservation>,
    network: Option<NetworkWorldObservation>,
) -> Vec<f32> {
    vec![
        pressure_q.map_or(0.0, |value| f32::from(value) / 10_000.0),
        if pressure_q.is_some() { 1.0 } else { 0.0 },
        thermal_q.map_or(0.0, |value| f32::from(value) / 10_000.0),
        if thermal_q.is_some() { 1.0 } else { 0.0 },
        if interaction_active { 1.0 } else { 0.0 },
        context_visual_q
            .filter(|value| value.is_finite())
            .map_or(0.0, |value| value.clamp(0.0, 1.0) as f32),
        if context_visual_q.is_some() { 1.0 } else { 0.0 },
        context_interaction_q
            .filter(|value| value.is_finite())
            .map_or(0.0, |value| value.clamp(0.0, 1.0) as f32),
        if context_interaction_q.is_some() {
            1.0
        } else {
            0.0
        },
        context_audio_active.map_or(0.0, |active| if active { 1.0 } else { 0.0 }),
        if context_audio_active.is_some() {
            1.0
        } else {
            0.0
        },
        if p95_cycle_ms.is_finite() {
            (p95_cycle_ms / 75.0).clamp(0.0, 4.0) as f32
        } else {
            4.0
        },
        if allow_speculation { 1.0 } else { 0.0 },
        match overhead_level {
            OverheadLevel::Nominal => 0.0,
            OverheadLevel::Guarded => 0.5,
            OverheadLevel::Constrained => 1.0,
        },
        webflow.map_or(0.0, |web| f32::from(web.active_navigations) / 64.0),
        webflow.map_or(0.0, |web| f32::from(web.confidence_q) / 10_000.0),
        webflow.map_or(0.0, |web| if web.vitals_available { 1.0 } else { 0.0 }),
        network.map_or(0.0, |flow| if flow.active { 1.0 } else { 0.0 }),
        network.map_or(0.0, |flow| f32::from(flow.confidence_q) / 10_000.0),
        network.map_or(0.0, |flow| {
            (flow.traffic_bps as f64 / (8.0 * 1024.0 * 1024.0)).clamp(0.0, 1.0) as f32
        }),
        network.map_or(0.0, |flow| if flow.sample_fresh { 1.0 } else { 0.0 }),
    ]
}

fn set_due_jobs(inputs: &mut SchedulerInputs, tick: &ValueSchedulerTickInput<'_>) {
    inputs.set_due(JobId::ReflexReasoningRefresh, true);
    inputs.set_due(JobId::WorldModelRefresh, true);
    inputs.set_due(
        JobId::GpuImagination,
        tick.allow_speculation && tick.cycle.is_multiple_of(20),
    );
    inputs.set_due(JobId::AisRuntimeRefresh, tick.cycle.is_multiple_of(20));
    inputs.set_due(JobId::HardwarePrediction, tick.cycle.is_multiple_of(10));
    inputs.set_due(
        JobId::HoltWintersRefresh,
        tick.cycle.is_multiple_of(tick.holt_cadence.max(1)),
    );
    inputs.set_due(
        JobId::PageReclaimRefresh,
        tick.cycle.is_multiple_of(tick.page_reclaim_cadence.max(1)),
    );
    inputs.set_due(JobId::PlannerAdviceRefresh, tick.cycle.is_multiple_of(15));
    inputs.set_due(
        JobId::PeriodicLearningMaintenance,
        tick.cycle.is_multiple_of(100),
    );
    inputs.set_due(JobId::TelemetryFlush, tick.cycle.is_multiple_of(20));
    inputs.set_due(JobId::SurvivalSimulation, survival_simulation_allowed(tick));
}

fn apply_survival_restrictions(inputs: &mut SchedulerInputs, advice: &SurvivalPrearmAdvice) {
    if advice.cancel_optional {
        for job in JobId::ALL {
            inputs.set_due(job, false);
        }
    } else if advice.reduce_speculation {
        for job in [
            JobId::GpuImagination,
            JobId::HardwarePrediction,
            JobId::SurvivalSimulation,
        ] {
            inputs.set_due(job, false);
        }
    }
    if advice.tune_budget {
        inputs.level = match inputs.level {
            SchedulerLevel::Nominal => SchedulerLevel::Guarded,
            SchedulerLevel::Guarded | SchedulerLevel::Constrained => SchedulerLevel::Constrained,
        };
    }
}

fn apply_continuity_restrictions(inputs: &mut SchedulerInputs, budget: &ContinuityBudget) {
    let continuity_sensitive = matches!(
        budget.state,
        ContinuityState::Protected | ContinuityState::Emergency | ContinuityState::Recovery
    );
    if !continuity_sensitive && !budget.deep_models_parked {
        return;
    }

    inputs.level = SchedulerLevel::Constrained;
    for job in [
        JobId::WorldModelRefresh,
        JobId::GpuImagination,
        JobId::AisRuntimeRefresh,
        JobId::HardwarePrediction,
        JobId::HoltWintersRefresh,
        JobId::PageReclaimRefresh,
        JobId::PlannerAdviceRefresh,
        JobId::PeriodicLearningMaintenance,
        JobId::SurvivalSimulation,
    ] {
        inputs.set_due(job, false);
    }
}

fn survival_simulation_allowed(tick: &ValueSchedulerTickInput<'_>) -> bool {
    tick.survival_simulation_pending
        && tick.allow_speculation
        && tick.profile_matches
        && !tick.kill_switch
        && !tick.sleeping
        && tick.pressure.is_finite()
        && tick.pressure_age <= Duration::from_secs(10)
        && tick.pressure < SURVIVAL_SIMULATION_MAX_PRESSURE
        && tick.p95_cycle_ms.is_finite()
        && tick.p95_cycle_ms < 75.0
        && thermal_q(tick.thermal_level).is_some_and(|level| level < 6_667)
}

fn set_cost(inputs: &mut SchedulerInputs, job: JobId, milliseconds: f64) {
    if milliseconds.is_finite() && milliseconds > 0.0 {
        inputs.set_cost_estimate_us(job, milliseconds * 1_000.0);
    }
}

fn map_level(level: OverheadLevel) -> SchedulerLevel {
    match level {
        OverheadLevel::Nominal => SchedulerLevel::Nominal,
        OverheadLevel::Guarded => SchedulerLevel::Guarded,
        OverheadLevel::Constrained => SchedulerLevel::Constrained,
    }
}

pub fn optional_job_allowed(
    scheduler_active: bool,
    legacy_allowed: bool,
    permit_present: bool,
) -> bool {
    legacy_allowed && (!scheduler_active || permit_present)
}

fn finite_unit_q(value: f64) -> Option<u16> {
    value
        .is_finite()
        .then(|| (value.clamp(0.0, 1.0) * 10_000.0).round() as u16)
}

fn thermal_q(level: &str) -> Option<u16> {
    match level.to_ascii_lowercase().as_str() {
        "nominal" | "normal" => Some(0),
        "fair" | "moderate" => Some(3_333),
        "serious" | "high" => Some(6_667),
        "critical" => Some(10_000),
        _ => None,
    }
}

fn stable_hash(value: &str) -> u64 {
    value
        .as_bytes()
        .iter()
        .fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
            (hash ^ u64::from(*byte)).wrapping_mul(0x1000_0000_01b3)
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use apollo_engine::engine::webflow_types::{WebFlowPhase, WebFlowSource};

    fn healthy_args() -> (bool, bool, bool, f64, u64, bool, bool) {
        (true, true, true, 30.0, 10, false, false)
    }

    /// Drive the runtime until it has banked `SHADOW_CYCLES_REQUIRED` healthy
    /// samples, and return the last metrics.
    ///
    /// Ticking exactly `SHADOW_CYCLES_REQUIRED` times and asserting that many
    /// valid cycles is a wall-clock claim in disguise: a sample counts only
    /// when `selection_latency_us <= 1000`, and that budget is production
    /// logic worth keeping. Inside a 3071-test parallel run the selection
    /// occasionally overruns it, the sample is correctly marked unhealthy, and
    /// the count comes up short — the scheduler behaving exactly as designed,
    /// failing a test that assumed the machine was idle.
    ///
    /// The cap is generous and still fails if promotion never happens, which
    /// is the defect this family is really guarding.
    /// As `tick_until_shadow_complete`, for the callers that set a field on
    /// each tick.
    fn tick_until_shadow_complete_with(
        runtime: &mut ValueSchedulerRuntime,
        adjust: impl Fn(&mut ValueSchedulerTickInput),
    ) -> ValueSchedulerTickMetrics {
        let mut last = ValueSchedulerTickMetrics::default();
        for cycle in 1..=(SHADOW_CYCLES_REQUIRED * 4) {
            let mut tick = input(cycle);
            adjust(&mut tick);
            last = runtime.tick(tick);
            if last.valid_cycles >= SHADOW_CYCLES_REQUIRED {
                return last;
            }
        }
        panic!(
            "never banked {SHADOW_CYCLES_REQUIRED} healthy samples (valid_cycles={}, blocker={:?})",
            last.valid_cycles, last.blocker
        );
    }

    fn tick_until_shadow_complete(
        runtime: &mut ValueSchedulerRuntime,
    ) -> ValueSchedulerTickMetrics {
        let mut last = ValueSchedulerTickMetrics::default();
        for cycle in 1..=(SHADOW_CYCLES_REQUIRED * 4) {
            last = runtime.tick(input(cycle));
            if last.valid_cycles >= SHADOW_CYCLES_REQUIRED {
                return last;
            }
        }
        panic!(
            "never banked {SHADOW_CYCLES_REQUIRED} healthy samples in {} ticks \
             (valid_cycles={}, blocker={:?})",
            SHADOW_CYCLES_REQUIRED * 4,
            last.valid_cycles,
            last.blocker
        );
    }

    /// The production latency gate and the contract test's bound are different
    /// claims that happened to share the number 1000.
    ///
    /// The test bound asked "is the selection algorithm fast", and a saturated
    /// machine broke it, so it was widened. This gate asks "was *this sample*
    /// taken while the machine was busy", and rejecting the sample is the
    /// correct answer to that — it is what keeps a contended cycle out of the
    /// shadow-window count. Widening it to chase a flaky test would silently
    /// admit exactly the samples it exists to refuse.
    ///
    /// So the threshold is pinned here, in behaviour rather than by reading a
    /// constant, and it moves only when somebody means to move it.
    #[test]
    fn the_selection_latency_gate_still_refuses_a_contended_sample() {
        let healthy =
            |latency| classify_sample(true, true, true, 10.0, latency, false, false).is_healthy();
        assert!(healthy(999), "a fast selection is a usable sample");
        assert!(healthy(1_000), "the boundary itself is still usable");
        assert!(
            !healthy(1_001),
            "past the budget the sample describes a busy machine, not the scheduler"
        );
        assert!(
            !healthy(1_314),
            "1314us is the figure that failed the contract test; production must \
             still reject it as a sample rather than treat it as evidence"
        );
    }

    #[test]
    fn a_sleeping_or_paused_daemon_names_its_own_reason() {
        let (p, t, pr, p95, lat, _, _) = healthy_args();
        assert_eq!(
            classify_sample(p, t, pr, p95, lat, false, true),
            SampleHealth::Sleeping,
            "sleep was invisible: the old blocker had no way to express it"
        );
        assert_eq!(
            classify_sample(p, t, pr, p95, lat, true, false),
            SampleHealth::KillSwitch
        );
        assert_eq!(SampleHealth::Sleeping.as_str(), "sleeping");
        assert_eq!(SampleHealth::KillSwitch.as_str(), "kill-switch");
    }

    #[test]
    fn an_operator_state_outranks_a_sensor_gap() {
        // A paused daemon must not be reported as a thermal fault.
        assert_eq!(
            classify_sample(false, false, false, f64::NAN, 9_999, true, true),
            SampleHealth::KillSwitch
        );
        assert_eq!(
            classify_sample(false, false, false, f64::NAN, 9_999, false, true),
            SampleHealth::Sleeping
        );
    }

    #[test]
    fn every_gate_maps_to_exactly_one_reason_slot() {
        let cases = [
            (
                classify_sample(true, true, true, 30.0, 10, false, false),
                None,
            ),
            (
                classify_sample(false, true, true, 30.0, 10, false, false),
                Some(0),
            ),
            (
                classify_sample(true, false, true, 30.0, 10, false, false),
                Some(1),
            ),
            (
                classify_sample(true, true, false, 30.0, 10, false, false),
                Some(2),
            ),
            (
                classify_sample(true, true, true, 80.0, 10, false, false),
                Some(3),
            ),
            (
                classify_sample(true, true, true, 30.0, 2_000, false, false),
                Some(4),
            ),
            (
                classify_sample(true, true, true, 30.0, 10, true, false),
                Some(5),
            ),
            (
                classify_sample(true, true, true, 30.0, 10, false, true),
                Some(6),
            ),
        ];
        let mut seen = Vec::new();
        for (health, expected_slot) in cases {
            assert_eq!(unhealthy_slot(health), expected_slot);
            if let Some(slot) = expected_slot {
                assert!(!seen.contains(&slot), "slot {slot} reused");
                seen.push(slot);
            }
        }
        assert_eq!(seen.len(), 7, "all seven refusal reasons are distinct");
    }

    #[test]
    fn a_non_finite_cycle_p95_is_refused_as_p95_not_as_a_healthy_sample() {
        assert_eq!(
            classify_sample(true, true, true, f64::NAN, 10, false, false),
            SampleHealth::CycleP95
        );
        assert_eq!(
            classify_sample(true, true, true, f64::INFINITY, 10, false, false),
            SampleHealth::CycleP95
        );
    }

    #[test]
    fn the_reason_breakdown_reconciles_with_the_unhealthy_total() {
        let mut runtime = ValueSchedulerRuntime::with_epoch(7);
        // Drive a mix of refusals through the counter path directly: the
        // breakdown must account for every unhealthy sample, with no residue.
        for health in [
            SampleHealth::Sleeping,
            SampleHealth::Sleeping,
            SampleHealth::KillSwitch,
            SampleHealth::ThermalUnavailable,
            SampleHealth::CycleP95,
        ] {
            runtime.invalid_samples_total = runtime.invalid_samples_total.saturating_add(1);
            runtime.invalid_unhealthy_total = runtime.invalid_unhealthy_total.saturating_add(1);
            if let Some(slot) = unhealthy_slot(health) {
                runtime.unhealthy_reasons[slot] = runtime.unhealthy_reasons[slot].saturating_add(1);
            }
        }
        let summed: u64 = runtime.unhealthy_reasons.iter().sum();
        assert_eq!(
            summed, runtime.invalid_unhealthy_total,
            "reasons must sum to the unhealthy total with no unclassified residue"
        );
        assert_eq!(runtime.unhealthy_reasons[6], 2, "sleeping counted twice");
        assert_eq!(runtime.unhealthy_reasons[5], 1);
    }

    fn input<'a>(cycle: u64) -> ValueSchedulerTickInput<'a> {
        ValueSchedulerTickInput {
            cycle,
            overhead_level: OverheadLevel::Nominal,
            allow_speculation: true,
            continuity_budget: ContinuityBudget {
                state: ContinuityState::Nominal,
                reason: "test".to_string(),
                rollout_phase: apollo_engine::engine::continuity::ContinuityRolloutPhase::Shadow,
                adaptive_budget_enforced: false,
                reason_budget_ms: 100,
                max_workers: 2,
                optional_rss_bytes: 32 * 1024 * 1024,
                persistence_allowed: true,
                speculation_allowed: true,
                deep_models_parked: false,
                max_soft_actions: 2,
                fallback_poll: Duration::from_secs(10),
            },
            holt_cadence: 1,
            page_reclaim_cadence: 10,
            pressure: 0.39,
            pressure_age: Duration::from_secs(1),
            thermal_level: "nominal",
            interaction_active: true,
            context_epoch: None,
            context_visual_q: None,
            context_interaction_q: None,
            context_audio_active: None,
            context_permissions_bits: 0,
            workload: "interactive",
            capability_revision: 1,
            kill_switch: false,
            sleeping: false,
            profile_matches: true,
            p95_cycle_ms: 35.0,
            holt_cost_ms: 0.1,
            page_reclaim_cost_ms: 0.2,
            survival_simulation_pending: false,
            survival_simulation_cost_ms: 0.0,
            survival_prearm_advice: None,
            survival_prearm_generation: 1,
            webflow_events: &[],
            webflow_observation: None,
            network_observation: None,
            rsi_optional_budget_scale: 1.0,
            rsi_family:
                apollo_engine::engine::self_improvement_foundry::ImprovementFamily::OptionalCadence,
        }
    }

    #[test]
    fn shadow_observes_but_never_executes() {
        let mut runtime = ValueSchedulerRuntime::with_epoch(7);
        let metrics = runtime.tick(input(20));
        assert_eq!(metrics.phase, "shadow");
        assert!(metrics.selected_jobs > 0);
        assert_eq!(runtime.scheduler.phase(), SchedulerPhase::Shadow);
        assert_eq!(runtime.scheduler.metrics().in_flight_jobs, 0);
    }

    #[test]
    fn shadow_counts_valid_survival_advice_without_changing_optional_plan() {
        let mut runtime = ValueSchedulerRuntime::with_epoch(7);
        runtime.tick(input(1));
        let advice = survival_advice(runtime.world_publisher.latest().identity, 2);
        let mut tick = input(2);
        tick.survival_prearm_advice = Some(&advice);
        let metrics = runtime.tick(tick);

        assert_eq!(metrics.phase, "shadow");
        assert_eq!(metrics.survival_prearm_would_apply_total, 1);
        assert_eq!(metrics.survival_prearm_applied_total, 0);
        assert!(metrics.survival_prearm_advice.is_some());
        assert!(runtime.take_handoff().is_none());
    }

    #[test]
    fn active_survival_advice_only_restricts_due_jobs_and_budget() {
        let identity = WorldIdentity {
            daemon_epoch: 7,
            revision: 2,
            workload_id: 11,
            capability_revision: 3,
            thermal_revision: 5,
            process_revision: 7,
            session_revision: 9,
            ..WorldIdentity::default()
        };
        let mut advice = survival_advice(identity, 20);
        advice.reduce_speculation = true;
        advice.tune_budget = true;
        let mut inputs = SchedulerInputs::with_due_jobs(
            SchedulerLevel::Nominal,
            &[
                JobId::GpuImagination,
                JobId::HardwarePrediction,
                JobId::SurvivalSimulation,
                JobId::WorldModelRefresh,
            ],
        );
        apply_survival_restrictions(&mut inputs, &advice);

        assert_eq!(inputs.level, SchedulerLevel::Guarded);
        assert!(!inputs.due[JobId::GpuImagination.index()]);
        assert!(!inputs.due[JobId::HardwarePrediction.index()]);
        assert!(!inputs.due[JobId::SurvivalSimulation.index()]);
        assert!(inputs.due[JobId::WorldModelRefresh.index()]);

        advice.cancel_optional = true;
        apply_survival_restrictions(&mut inputs, &advice);
        assert!(JobId::ALL.into_iter().all(|job| !inputs.due[job.index()]));
    }

    #[test]
    fn stale_or_paused_survival_advice_is_rejected_before_scheduler_restrictions() {
        let identity = WorldIdentity {
            daemon_epoch: 7,
            revision: 10,
            workload_id: 11,
            capability_revision: 3,
            thermal_revision: 5,
            process_revision: 7,
            session_revision: 9,
            ..WorldIdentity::default()
        };
        let advice = survival_advice(identity, 12);
        let mut stale = identity;
        stale.revision = 13;
        assert!(!advice.is_valid_for(stale, 12));
        let mut sleeping = identity;
        sleeping.sleeping = true;
        assert!(!advice.is_valid_for(sleeping, 11));
        let mut changed_capability = identity;
        changed_capability.capability_revision = 4;
        assert!(!advice.is_valid_for(changed_capability, 11));

        let mut tick = input(11);
        tick.survival_prearm_advice = Some(&advice);
        tick.survival_prearm_generation = 2;
        let metrics = ValueSchedulerRuntime::with_epoch(7).tick(tick);
        assert_eq!(metrics.survival_prearm_rejected, 1);
        assert!(metrics.survival_prearm_advice.is_none());
    }

    fn survival_advice(identity: WorldIdentity, valid_through_cycle: u64) -> SurvivalPrearmAdvice {
        SurvivalPrearmAdvice {
            identity,
            generation: 1,
            strategy_id: 1,
            source_episode_id: Some(1),
            recurrence_episode_id: 2,
            context_match_q: 9_000,
            strategy_uncertainty_q: 1_000,
            advised_cycle: valid_through_cycle.saturating_sub(1),
            valid_through_cycle,
            cancel_optional: false,
            reduce_speculation: false,
            tune_budget: false,
            interaction_qos_support: false,
            interactive_io_support: false,
            temporal_boost_support: false,
        }
    }

    #[test]
    fn survival_simulation_stays_observational_while_scheduler_is_shadow() {
        let mut runtime = ValueSchedulerRuntime::with_epoch(7);
        runtime.connect_handoff_jobs(&[JobId::SurvivalSimulation]);
        let mut tick = input(1);
        tick.survival_simulation_pending = true;
        let metrics = runtime.tick(tick);

        assert_eq!(metrics.phase, "shadow");
        assert!(runtime.take_handoff().is_none());
        assert_eq!(runtime.scheduler.metrics().in_flight_jobs, 0);
    }

    #[test]
    fn disconnected_survival_job_never_receives_a_permit() {
        let mut runtime = ValueSchedulerRuntime::with_epoch(7);
        runtime.connect_handoff_jobs(&[JobId::HardwarePrediction]);
        tick_until_shadow_complete_with(&mut runtime, |tick| {
            tick.survival_simulation_pending = true;
        });

        let mut tick = input(510);
        tick.survival_simulation_pending = true;
        runtime.tick(tick);
        let handoff = runtime.take_handoff().expect("hardware-only handoff");
        assert!(handoff
            .permits()
            .iter()
            .all(|permit| permit.job_id() != JobId::SurvivalSimulation));
    }

    #[test]
    fn connected_pending_survival_work_requires_active_and_healthy_conditions() {
        let mut runtime = ValueSchedulerRuntime::with_epoch(7);
        runtime.connect_handoff_jobs(&[JobId::SurvivalSimulation]);
        tick_until_shadow_complete_with(&mut runtime, |tick| {
            tick.survival_simulation_pending = true;
        });

        let mut active = input(SHADOW_CYCLES_REQUIRED + 1);
        active.survival_simulation_pending = true;
        let metrics = runtime.tick(active);
        let handoff = runtime.take_handoff().expect("survival handoff");
        assert_eq!(metrics.phase, "active");
        assert_eq!(handoff.len(), 1);
        assert_eq!(handoff.permits()[0].job_id(), JobId::SurvivalSimulation);

        let mut pressured = input(SHADOW_CYCLES_REQUIRED + 2);
        pressured.survival_simulation_pending = true;
        pressured.pressure = 0.9;
        runtime.tick(pressured);
        assert!(runtime.take_handoff().is_none());
    }

    #[test]
    fn survival_due_gate_refuses_kill_sleep_and_pressure() {
        let mut inputs = SchedulerInputs::default();
        let mut tick = input(1);
        tick.survival_simulation_pending = true;
        set_due_jobs(&mut inputs, &tick);
        assert!(inputs.due[JobId::SurvivalSimulation.index()]);

        for rejected in [
            {
                let mut value = input(2);
                value.survival_simulation_pending = true;
                value.kill_switch = true;
                value
            },
            {
                let mut value = input(3);
                value.survival_simulation_pending = true;
                value.sleeping = true;
                value
            },
            {
                let mut value = input(4);
                value.survival_simulation_pending = true;
                value.pressure = 0.9;
                value
            },
        ] {
            let mut inputs = SchedulerInputs::default();
            set_due_jobs(&mut inputs, &rejected);
            assert!(!inputs.due[JobId::SurvivalSimulation.index()]);
        }
    }

    #[test]
    fn stale_pressure_is_reported_instead_of_nominal() {
        let mut runtime = ValueSchedulerRuntime::with_epoch(7);
        let mut stale = input(1);
        stale.pressure_age = Duration::from_secs(11);
        let metrics = runtime.tick(stale);
        assert_eq!(metrics.blocker, "pressure-stale");
        assert_eq!(metrics.valid_cycles, 0);
        assert_eq!(metrics.invalid_samples_total, 1);
    }

    #[test]
    fn five_hundred_observations_still_report_legacy_bypass() {
        let mut runtime = ValueSchedulerRuntime::with_epoch(7);
        let last = tick_until_shadow_complete(&mut runtime);
        assert!(last.valid_cycles >= SHADOW_CYCLES_REQUIRED);
        assert_eq!(last.blocker, "legacy-bypass");
        assert_eq!(last.phase, "shadow");
    }

    #[test]
    fn connected_handoff_promotes_after_warmup_and_yields_bounded_work() {
        let mut runtime = ValueSchedulerRuntime::with_epoch(7);
        runtime.connect_handoff();
        let warm = tick_until_shadow_complete(&mut runtime);
        assert_eq!(warm.phase, "shadow");

        let metrics = runtime.tick(input(SHADOW_CYCLES_REQUIRED + 1));
        let handoff = runtime.take_handoff().expect("active handoff");

        assert_eq!(metrics.phase, "active");
        assert!(metrics.blocker.is_empty());
        assert!(!handoff.is_empty());
        assert!(handoff.len() <= apollo_engine::engine::value_scheduler::MAX_IN_FLIGHT_OPTIONAL);
        assert!(runtime.take_handoff().is_none());
    }

    #[test]
    fn scoped_handoff_only_yields_jobs_with_real_consumers() {
        let mut runtime = ValueSchedulerRuntime::with_epoch(7);
        runtime.connect_handoff_jobs(&[JobId::HardwarePrediction]);
        tick_until_shadow_complete(&mut runtime);

        let metrics = runtime.tick(input(510));
        let handoff = runtime.take_handoff().expect("hardware handoff");

        assert_eq!(metrics.phase, "active");
        assert_eq!(handoff.len(), 1);
        assert_eq!(handoff.permits()[0].job_id(), JobId::HardwarePrediction);
    }

    #[test]
    fn active_scheduler_requires_a_permit_while_shadow_preserves_legacy_execution() {
        assert!(optional_job_allowed(false, true, false));
        assert!(!optional_job_allowed(true, true, false));
        assert!(optional_job_allowed(true, true, true));
        assert!(!optional_job_allowed(true, false, true));
    }

    #[test]
    fn continuity_parks_deep_optional_jobs_but_preserves_reflex_and_telemetry() {
        use apollo_engine::engine::continuity::{
            ContinuityBudget, ContinuityRolloutPhase, ContinuityState,
        };

        let mut inputs = SchedulerInputs::nominal_all_due();
        let budget = ContinuityBudget {
            state: ContinuityState::Protected,
            reason: "media-active".to_string(),
            rollout_phase: ContinuityRolloutPhase::Shadow,
            adaptive_budget_enforced: false,
            reason_budget_ms: 20,
            max_workers: 1,
            optional_rss_bytes: 0,
            persistence_allowed: false,
            speculation_allowed: false,
            deep_models_parked: false,
            max_soft_actions: 2,
            fallback_poll: Duration::from_secs(10),
        };

        apply_continuity_restrictions(&mut inputs, &budget);

        assert!(inputs.due[JobId::ReflexReasoningRefresh.index()]);
        assert!(inputs.due[JobId::TelemetryFlush.index()]);
        for job in [
            JobId::WorldModelRefresh,
            JobId::GpuImagination,
            JobId::AisRuntimeRefresh,
            JobId::HardwarePrediction,
            JobId::HoltWintersRefresh,
            JobId::PageReclaimRefresh,
            JobId::PlannerAdviceRefresh,
            JobId::PeriodicLearningMaintenance,
            JobId::SurvivalSimulation,
        ] {
            assert!(!inputs.due[job.index()], "{job:?} must be parked");
        }
        assert_eq!(inputs.level, SchedulerLevel::Constrained);
    }

    #[test]
    fn terminal_acknowledgement_releases_claimed_work() {
        let mut runtime = ValueSchedulerRuntime::with_epoch(7);
        runtime.connect_handoff();
        tick_until_shadow_complete(&mut runtime);
        runtime.tick(input(SHADOW_CYCLES_REQUIRED + 1));
        let handoff = runtime.take_handoff().expect("active handoff");
        let permit = handoff.permits()[0].clone();

        assert_eq!(
            runtime.acknowledge(&permit, 100, JobCompletionStatus::Succeeded),
            CompletionDisposition::Accepted
        );
        assert_eq!(runtime.scheduler.metrics().success_total, 1);
        assert!(runtime.scheduler.metrics().in_flight_jobs <= 3);
    }

    #[test]
    fn an_unclaimed_batch_is_discarded_before_the_next_plan() {
        let mut runtime = ValueSchedulerRuntime::with_epoch(7);
        runtime.connect_handoff();
        tick_until_shadow_complete(&mut runtime);
        runtime.tick(input(SHADOW_CYCLES_REQUIRED + 1));
        let selected = runtime
            .pending_handoff
            .as_ref()
            .expect("unclaimed handoff")
            .len() as u64;

        runtime.tick(input(SHADOW_CYCLES_REQUIRED + 2));

        assert_eq!(
            runtime.scheduler.metrics().handoff_discarded_total,
            selected
        );
        assert_eq!(runtime.scheduler.metrics().completed_total, 0);
        assert!(runtime.scheduler.metrics().in_flight_jobs <= 4);
    }

    #[test]
    fn world_identity_changes_only_when_the_observed_context_changes() {
        let mut runtime = ValueSchedulerRuntime::with_epoch(7);
        runtime.tick(input(1));
        let first = runtime.world_publisher.latest();
        runtime.tick(input(2));
        let stable = runtime.world_publisher.latest();
        assert_eq!(
            first.identity.process_revision,
            stable.identity.process_revision
        );
        assert!(stable.event_watermark > first.event_watermark);

        let mut changed = input(3);
        changed.workload = "browser";
        runtime.tick(changed);
        let changed = runtime.world_publisher.latest();
        assert!(changed.identity.process_revision > stable.identity.process_revision);
        assert_eq!(runtime.world_publisher.retained_len(), 3);
    }

    #[test]
    fn missing_sensor_values_have_explicit_feature_masks() {
        let features = world_features(
            None,
            None,
            false,
            None,
            None,
            None,
            f64::NAN,
            false,
            OverheadLevel::Constrained,
            None,
            None,
        );
        assert_eq!(&features[..5], &[0.0, 0.0, 0.0, 0.0, 0.0]);
        assert_eq!(features[11], 4.0);
        assert_eq!(features[13], 1.0);
    }

    #[test]
    fn webflow_observation_is_published_in_the_same_world_revision() {
        let mut runtime = ValueSchedulerRuntime::with_epoch(7);
        let mut tick = input(1);
        tick.webflow_observation = Some(WebWorldObservation {
            accepted_events: 1,
            active_navigations: 1,
            last_phase: Some(WebFlowPhase::Started),
            source: Some(WebFlowSource::ExtensionLifecycle),
            confidence_q: 9_000,
            last_event_age_ms: Some(2),
            vitals_available: false,
        });
        let metrics = runtime.tick(tick);
        assert_eq!(
            metrics
                .world_snapshot
                .expect("world")
                .web
                .expect("web observation")
                .active_navigations,
            1
        );
    }

    #[test]
    fn universal_network_observation_is_published_in_the_same_world_revision() {
        let mut runtime = ValueSchedulerRuntime::with_epoch(7);
        let mut tick = input(1);
        tick.network_observation = Some(NetworkWorldObservation {
            active: true,
            inferred: true,
            target_available: true,
            socket_active: true,
            sample_fresh: true,
            interaction_active: true,
            traffic_bps: 240_000,
            confidence_q: 5_000,
        });
        let metrics = runtime.tick(tick);
        assert!(
            metrics
                .world_snapshot
                .expect("world")
                .network
                .expect("network observation")
                .active
        );
    }
}

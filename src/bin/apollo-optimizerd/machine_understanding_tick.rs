//! Read-only bridge from the daemon's already refreshed sysinfo / world
//! snapshots into the bounded machine understanding runtime.
//! A reserved RSS endpoint can read one already-pinned process between
//! censuses. No extra system-wide scan, personal content or actuator call.

use std::collections::{BTreeMap, VecDeque};
use std::path::PathBuf;
use std::sync::mpsc::{self, SyncSender, TrySendError};
use std::sync::Arc;
use std::time::Instant;

use super::launchd_service_collector::{
    LaunchdServiceCollector, ScanJobEvent, ServiceJob, ServiceScan,
};
use super::understanding_admission_worker::UnderstandingAdmissionWorker;
use apollo_engine::engine::capability_graph::{CapabilityGraph, CapabilityState};
use apollo_engine::engine::cg_display;
use apollo_engine::engine::cognitive_generation::GenerationStore;
use apollo_engine::engine::machine_understanding::{
    process_instance_id_precise, BoundedProcessSampler, DescriptorId, EntityId, EntityKind,
    ExpansionPlanner, ExpansionWorker, FactId, FactValue, GapDetector, IngestDisposition,
    MachineFact, MachineUnderstandingCheckpoint, MachineUnderstandingRuntime,
    MachineUnderstandingSnapshot, ObservationQuality, ProcessSamplingScope, ProducerPermit,
    RelationKind, SourceId, SourceStatus, UnderstandingCycleInput, UnderstandingIdentity,
    UnderstandingOrigin, UnderstandingProjection, UnderstandingStore, WorkloadClass,
    DESC_APOLLO_CYCLE, DESC_APOLLO_CYCLE_ELAPSED, DESC_CAPABILITY, DESC_CONSOLE_SESSION,
    DESC_DISPLAY_ATTACHED, DESC_DISPLAY_COUNT, DESC_HOST_CPU_BUSY, DESC_LAUNCHD_RUNNING,
    DESC_NETWORK_BYTES_PER_SEC, DESC_PARENT, DESC_PRESSURE, DESC_PROCESS_CPU, DESC_PROCESS_MEMORY,
    DESC_SESSION, MAX_INGEST_BATCH,
};
use apollo_engine::engine::process_identity::ProcessIdentity;
use apollo_engine::engine::rsi::GenerationId;
use apollo_engine::engine::world_state::{WorldIdentity, WorldStateSnapshot};
use sysinfo::System;

const PROCESS_SOURCE: SourceId = SourceId(1);
const SESSION_SOURCE: SourceId = SourceId(2);
const CAPABILITY_SOURCE: SourceId = SourceId(3);
const DISPLAY_SOURCE: SourceId = SourceId(4);
const LAUNCHD_SOURCE: SourceId = SourceId(5);
const HOST_SOURCE: SourceId = SourceId(6);
const CONSOLE_SOURCE: SourceId = SourceId(7);
/// Aggregated, inferred TCP traffic exposed only as Proxy, never Direct.
const NETWORK_PROXY_SOURCE: SourceId = SourceId(8);
const MAX_PROCESSES_PER_REFRESH: usize = 8;
/// One two-PID native opportunity per 2s, only in existing optional-safe
/// cycles; no extra system-wide inventory scan. This is shorter than Source1
/// Direct's immutable 5s TTL, unlike the ~16s ordinary sysinfo census.
const CACHED_NATIVE_SAMPLE_INTERVAL_NS: u64 = 2_000_000_000;
const MAX_CACHED_INVENTORY_AGE_NS: u64 = 20_000_000_000;
/// A live Joint window owns at most one separately authenticated native RSS
/// acquisition, never the entire Source1 fair 2-second opportunity.
fn cached_native_source1_budget(joint_pending: bool) -> usize {
    2usize.saturating_sub(usize::from(joint_pending))
}
// A bounded per-tick batch is a compile-time invariant, not a runtime check
// that optimizers may eliminate before producing any diagnostic.
const _: () = assert!(MAX_PROCESSES_PER_REFRESH * 3 <= MAX_INGEST_BATCH);
const MAX_TRACKED_PROCESS_IDENTITIES: usize = 2_048;
const FACT_TTL_NS: u64 = 5_000_000_000;
const JOINT_PRESSURE_MAX_AGE: std::time::Duration = std::time::Duration::from_millis(500);
const PERSIST_INTERVAL_NS: u64 = 60_000_000_000;
// A launchctl table is a point-in-time observation. Without a liveness
// subscription, a service that exits cannot be called running for a minute.
const SERVICE_TTL_NS: u64 = FACT_TTL_NS;
const MAX_SERVICES_PER_TICK: usize = 4;
const SERVICE_REFRESH_NS: u64 = 30_000_000_000;

/// The owner has actually removed an event from its bounded queue. If its
/// independent monotonic receipt cannot be obtained, that event is LOST for
/// prequential purposes even though the worker successfully sent it.
fn technical_owner_receipt_or_loss(
    runtime: &mut MachineUnderstandingRuntime,
    stamp: Option<u64>,
) -> Option<u64> {
    match stamp {
        Some(ns) if ns > 0 => Some(ns),
        _ => {
            runtime.report_technical_event_delivery_loss(1);
            None
        }
    }
}

/// Provenance of one *completed* daemon loop. This is not the rolling p95,
/// a human UX label or a future measurement. It is passed from the actual
/// end-of-cycle Stopwatch and consumed once by the next owner tick.
#[derive(Debug, Clone, Copy)]
struct CompletedCycleSample {
    world: WorldIdentity,
    cycle: u64,
    observed_host_ns: u64,
    elapsed_ms: f64,
}

pub struct MachineUnderstandingDaemon {
    runtime: MachineUnderstandingRuntime,
    process_permit: ProducerPermit,
    host_permit: ProducerPermit,
    session_permit: ProducerPermit,
    capability_permit: ProducerPermit,
    display_permit: ProducerPermit,
    console_permit: ProducerPermit,
    network_proxy_permit: ProducerPermit,
    launchd_permit: ProducerPermit,
    process_generation: u64,
    host_generation: u64,
    session_generation: u64,
    capability_generation: u64,
    display_generation: u64,
    console_generation: u64,
    network_proxy_generation: u64,
    launchd_generation: u64,
    process_sequence: u64,
    host_sequence: u64,
    session_sequence: u64,
    capability_sequence: u64,
    display_sequence: u64,
    console_sequence: u64,
    network_proxy_sequence: u64,
    launchd_sequence: u64,
    last_display_ns: u64,
    last_console_ns: u64,
    console_uid: Option<u32>,
    /// Prevent rescanning the whole model every cycle while a console or
    /// display producer remains absent. These latches are scoped to the
    /// current producer generation, never durable across restart/renewal.
    console_silence_reported: bool,
    display_silence_reported: bool,
    console_context_revision: u64,
    display_ids: Vec<u32>,
    process_offset: usize,
    process_sampler: BoundedProcessSampler,
    last_real_process_census_ns: Option<u64>,
    last_cached_native_opportunity_ns: u64,
    /// Actual native clock from this tick; never the cached sysinfo timestamp.
    latest_native_process_sample_ns: Option<u64>,
    /// Unlike shares_live_scope, this observes every accepted class/hash
    /// transition, including A→B→A between two process-table refreshes.
    last_process_sampling_workload: Option<(WorkloadClass, u64)>,
    /// The genuine sensor's age, not the re-stamped fact publication clock.
    joint_pressure_age_for_tick: Option<(u64, std::time::Duration)>,
    /// Tick stamp, reconstructed monotonic sample stamp, exact producer
    /// Instant, host fraction. The producer Instant is the dedup identity:
    /// reconstructing a monotonic timestamp may introduce clock-pair jitter.
    host_cpu_for_tick: Option<(u64, u64, Instant, f64)>,
    last_host_cpu_sample_at: Option<Instant>,
    completed_cycle_sample: Option<CompletedCycleSample>,
    last_completed_cycle_ingested: u64,
    /// Real VM acquisition and its original monotonic publication identity.
    /// Repeated daemon ticks can never turn one cached pressure into labels.
    host_pressure_for_tick: Option<(u64, u64, Instant, u64, f64)>,
    last_host_pressure_sample: Option<(Instant, u64)>,
    pressure_new_this_tick: bool,
    process_instances: BTreeMap<u32, EntityId>,
    launchd: LaunchdServiceCollector,
    launchd_pending: VecDeque<ServiceJob>,
    last_launchd_request_ns: u64,
    writer: Option<SyncSender<MachineUnderstandingCheckpoint>>,
    last_persist_ns: u64,
    research_worker: ExpansionWorker,
    last_research_ns: u64,
    admission_worker: UnderstandingAdmissionWorker,
    last_admission_request_ns: u64,
    current: Arc<MachineUnderstandingSnapshot>,
    /// Immutable sampled-world lineage independent of metadata-only
    /// owner admission/retirement republishing.
    last_world_sample_host_ns: Option<u64>,
    last_world_sample_daemon_epoch: Option<u64>,
}

impl MachineUnderstandingDaemon {
    /// The main loop calls this only AFTER completing a real cycle. A
    /// logically unique (epoch, cycle, acquisition time) survives until the
    /// next tick, without turning the previous rolling p95 into a new label.
    pub fn set_completed_cycle_sample(
        &mut self,
        world: WorldIdentity,
        cycle: u64,
        observed_host_ns: u64,
        elapsed: std::time::Duration,
    ) {
        let elapsed_ms = elapsed.as_secs_f64() * 1_000.0;
        if cycle > self.last_completed_cycle_ingested
            && self
                .completed_cycle_sample
                .is_none_or(|previous| cycle > previous.cycle)
            && world.daemon_epoch > 0
            && observed_host_ns > 0
            && elapsed_ms.is_finite()
            && (0.0..=120_000.0).contains(&elapsed_ms)
        {
            self.completed_cycle_sample = Some(CompletedCycleSample {
                world,
                cycle,
                observed_host_ns,
                elapsed_ms,
            });
        }
    }

    /// Accept only owner-measured age for this exact tick. This is bounded-age
    /// temporal association, NOT proof of atomic simultaneous sensors.
    pub fn set_joint_pressure_age(&mut self, now_ns: u64, age: std::time::Duration) {
        self.joint_pressure_age_for_tick = Some((now_ns, age));
    }
    #[cfg(test)]
    pub fn set_host_cpu_busy(
        &mut self,
        tick_ns: u64,
        sample_ns: u64,
        sampled_at: Instant,
        busy: f64,
    ) {
        self.set_host_cpu_busy_with_receipt(tick_ns, tick_ns, sample_ns, sampled_at, busy);
    }

    /// A Mach CPU poll is independent of the earlier world/tick timestamp.
    /// Accept a physical acquisition completed *after* that earlier snapshot
    /// only with a second, real owner monotonic receipt pair. We preserve the
    /// original Mach Instant and the original tick identity, not a synthetic
    /// tick-start observation. Ingest separately checks issuance >= acquisition.
    pub fn set_host_cpu_busy_with_receipt(
        &mut self,
        tick_ns: u64,
        receipt_ns: u64,
        sample_ns: u64,
        sampled_at: Instant,
        busy: f64,
    ) {
        self.host_cpu_for_tick = (tick_ns > 0
            && receipt_ns >= tick_ns
            && sample_ns > 0
            && sample_ns <= receipt_ns
            && receipt_ns - sample_ns <= 3_000_000_000
            && busy.is_finite()
            && (0.0..=1.0).contains(&busy))
        .then_some((tick_ns, sample_ns, sampled_at, busy));
    }
    pub fn set_host_pressure_sample(
        &mut self,
        tick_ns: u64,
        sample_ns: u64,
        sampled_at: Instant,
        generation: u64,
        physical_pressure: f64,
    ) {
        self.host_pressure_for_tick = (tick_ns > 0
            && sample_ns > 0
            && sample_ns <= tick_ns
            && tick_ns - sample_ns <= 2_000_000_000
            && generation > 0
            && physical_pressure.is_finite()
            && (0.0..=1.0).contains(&physical_pressure))
        .then_some((
            tick_ns,
            sample_ns,
            sampled_at,
            generation,
            physical_pressure,
        ));
    }
    pub fn new(world: &WorldStateSnapshot, installation_id: u64, storage: Option<PathBuf>) -> Self {
        let identity = understanding_identity(world);
        let origin = UnderstandingOrigin {
            installation_id,
            schema_version: 1,
        };
        let mut runtime = MachineUnderstandingRuntime::new(identity, origin);
        let writer = storage.map(|directory| {
            let store = UnderstandingStore::new(directory);
            if let Ok(Some(checkpoint)) = store.load(origin) {
                // The checkpoint carries no live permit/PID/freshness and
                // cannot grant authority on this daemon epoch.
                let _ = checkpoint.restore_into(&mut runtime);
            }
            let (sender, receiver) = mpsc::sync_channel(1);
            let _ = std::thread::Builder::new()
                .name("apollo-understanding-io".into())
                .spawn(move || {
                    while let Ok(checkpoint) = receiver.recv() {
                        if let Err(error) = store.save_checkpoint(checkpoint) {
                            tracing::warn!(%error, "machine understanding checkpoint failed");
                        }
                    }
                });
            sender
        });
        let process_permit = runtime
            .authorize_source(
                PROCESS_SOURCE,
                1,
                identity.consent_revision,
                &[DESC_PROCESS_MEMORY, DESC_PROCESS_CPU, DESC_PARENT],
                true,
            )
            .expect("fixed process source registration");
        let host_permit = runtime
            .authorize_source(
                HOST_SOURCE,
                1,
                identity.consent_revision,
                &[
                    DESC_PRESSURE,
                    DESC_APOLLO_CYCLE,
                    DESC_APOLLO_CYCLE_ELAPSED,
                    DESC_HOST_CPU_BUSY,
                ],
                true,
            )
            .expect("fixed host telemetry registration");
        let session_permit = runtime
            .authorize_source(
                SESSION_SOURCE,
                1,
                identity.consent_revision,
                &[DESC_SESSION],
                false,
            )
            .expect("fixed session source registration");
        let capability_permit = runtime
            .authorize_source(
                CAPABILITY_SOURCE,
                1,
                identity.consent_revision,
                &[DESC_CAPABILITY],
                true,
            )
            .expect("fixed capability source registration");
        let display_permit = runtime
            .authorize_source(
                DISPLAY_SOURCE,
                1,
                identity.consent_revision,
                &[DESC_CAPABILITY, DESC_DISPLAY_ATTACHED, DESC_DISPLAY_COUNT],
                true,
            )
            .expect("fixed CoreGraphics display source registration");
        let console_permit = runtime
            .authorize_source(
                CONSOLE_SOURCE,
                1,
                identity.consent_revision,
                &[DESC_CONSOLE_SESSION],
                true,
            )
            .expect("fixed /dev/console observation source registration");
        let network_proxy_permit = runtime
            .authorize_source(
                NETWORK_PROXY_SOURCE,
                1,
                identity.consent_revision,
                &[DESC_NETWORK_BYTES_PER_SEC],
                false,
            )
            .expect("bounded network proxy source registration");
        let launchd = LaunchdServiceCollector::new();
        let launchd_permit = runtime
            .authorize_source(
                LAUNCHD_SOURCE,
                1,
                identity.consent_revision,
                &[DESC_LAUNCHD_RUNNING],
                true,
            )
            .expect("fixed read-only launchd source registration");
        if !launchd.supported() {
            runtime.mark_unavailable_source(LAUNCHD_SOURCE, SourceStatus::Unsupported);
        }
        let current = runtime.snapshot();
        Self {
            runtime,
            process_permit,
            host_permit,
            session_permit,
            capability_permit,
            display_permit,
            console_permit,
            network_proxy_permit,
            launchd_permit,
            process_generation: 1,
            host_generation: 1,
            session_generation: 1,
            capability_generation: 1,
            display_generation: 1,
            console_generation: 1,
            network_proxy_generation: 1,
            launchd_generation: 1,
            process_sequence: 0,
            host_sequence: 0,
            session_sequence: 0,
            capability_sequence: 0,
            display_sequence: 0,
            console_sequence: 0,
            network_proxy_sequence: 0,
            launchd_sequence: 0,
            last_display_ns: 0,
            last_console_ns: 0,
            console_uid: read_console_uid(),
            console_silence_reported: false,
            display_silence_reported: false,
            console_context_revision: 1,
            display_ids: Vec::new(),
            process_offset: 0,
            process_sampler: BoundedProcessSampler::default(),
            last_real_process_census_ns: None,
            last_cached_native_opportunity_ns: 0,
            latest_native_process_sample_ns: None,
            last_process_sampling_workload: None,
            joint_pressure_age_for_tick: None,
            host_cpu_for_tick: None,
            last_host_cpu_sample_at: None,
            completed_cycle_sample: None,
            last_completed_cycle_ingested: 0,
            host_pressure_for_tick: None,
            last_host_pressure_sample: None,
            pressure_new_this_tick: false,
            process_instances: BTreeMap::new(),
            launchd,
            launchd_pending: VecDeque::new(),
            last_launchd_request_ns: 0,
            writer,
            last_persist_ns: 0,
            research_worker: ExpansionWorker::default(),
            last_research_ns: 0,
            admission_worker: UnderstandingAdmissionWorker::new(),
            last_admission_request_ns: 0,
            current,
            last_world_sample_host_ns: None,
            last_world_sample_daemon_epoch: None,
        }
    }

    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub fn tick(
        &mut self,
        world: &WorldStateSnapshot,
        system: &System,
        process_table_refreshed: bool,
        capabilities: &CapabilityGraph,
        pressure: Option<f64>,
        cycle_p95_ms: Option<f32>,
        workload: WorkloadClass,
        optional_safe: bool,
        now_ns: u64,
    ) -> Arc<MachineUnderstandingSnapshot> {
        // Compatibility path for deterministic in-memory tests. The live
        // daemon always supplies the separately acquired physical clocks.
        self.tick_with_physical_times(
            world,
            system,
            process_table_refreshed,
            process_table_refreshed.then_some(now_ns),
            capabilities,
            pressure,
            cycle_p95_ms,
            workload,
            optional_safe,
            now_ns,
            || Some(now_ns),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn tick_with_physical_times(
        &mut self,
        world: &WorldStateSnapshot,
        system: &System,
        process_table_refreshed: bool,
        census_observed_ns: Option<u64>,
        capabilities: &CapabilityGraph,
        pressure: Option<f64>,
        cycle_p95_ms: Option<f32>,
        workload: WorkloadClass,
        optional_safe: bool,
        now_ns: u64,
        mut issuance_clock: impl FnMut() -> Option<u64>,
    ) -> Arc<MachineUnderstandingSnapshot> {
        // A failed or skipped cycle must not leave a previous age grant live.
        let pressure_age = self.joint_pressure_age_for_tick.take();
        let cpu_for_tick = self.host_cpu_for_tick.take();
        let pressure_for_tick = self.host_pressure_for_tick.take();
        let mut accepted_pressure_receipt_ns = None;
        let mut accepted_cpu_receipt_ns = None;
        self.pressure_new_this_tick = false;
        let pressure_age_verified = joint_pressure_age_acceptable(pressure_age, now_ns);
        let started = Instant::now();
        self.latest_native_process_sample_ns = None;
        let mut console_observed = false;
        if now_ns > 0 && now_ns.saturating_sub(self.last_console_ns) >= 5_000_000_000 {
            self.last_console_ns = now_ns;
            let current_uid = read_console_uid();
            console_observed = current_uid.is_some();
            if current_uid != self.console_uid {
                self.console_uid = current_uid;
                self.console_context_revision = self.console_context_revision.saturating_add(1);
            }
        }
        let mut identity = understanding_identity(world);
        identity.context_revision = identity
            .context_revision
            .saturating_add(self.console_context_revision.saturating_sub(1));
        let previous = self.current.identity;
        let changed = !previous.shares_live_scope(&identity);
        if !self.runtime.begin_cycle(UnderstandingCycleInput {
            identity,
            now_host_ns: now_ns,
            workload,
            cycle_p95_ms,
            optional_work_allowed: optional_safe,
        }) {
            // An invalid/rejected world tick cannot preserve an apparently
            // uninterrupted process cohort across an unknown time boundary.
            self.process_sampler.reset_scope();
            self.last_process_sampling_workload = None;
            return Arc::clone(&self.current);
        }
        let new_workload = (workload, identity.world.workload_id);
        if changed || !optional_safe || self.last_process_sampling_workload != Some(new_workload) {
            // Owner observes this class EVERY accepted world tick. Delayed
            // cached-table refreshes cannot erase an intervening B episode.
            self.process_sampler.reset_scope();
        }
        self.last_process_sampling_workload = Some(new_workload);
        if changed {
            self.renew_sources(identity);
            self.last_real_process_census_ns = None;
            self.research_worker.cancel();
            self.launchd_pending.clear();
            // No prior Mach sample may be republished as a fresh observation
            // after a daemon/world authority change.
            self.last_host_cpu_sample_at = Some(Instant::now());
            self.last_host_pressure_sample = Some((Instant::now(), 0));
        }
        // Real completed-cycle stopwatch receipt, acquired after the prior
        // tail. Do not re-stamp that measurement with this tick's clock.
        if let Some(sample) = self.completed_cycle_sample.take() {
            let previous = sample.world;
            let current = identity.world;
            let same_scope = previous.daemon_epoch == current.daemon_epoch
                && previous.workload_id == current.workload_id
                && previous.capability_revision == current.capability_revision
                && previous.thermal_revision == current.thermal_revision
                && previous.process_revision == current.process_revision
                && previous.session_revision == current.session_revision
                && previous.sleeping == current.sleeping
                && previous.kill_switch == current.kill_switch
                && previous.revision <= current.revision;
            if same_scope
                && sample.cycle > self.last_completed_cycle_ingested
                && sample.observed_host_ns <= now_ns
                && now_ns.saturating_sub(sample.observed_host_ns) <= FACT_TTL_NS
            {
                let mut fact = self.fact(
                    HOST_SOURCE,
                    DESC_APOLLO_CYCLE_ELAPSED,
                    EntityId(1),
                    EntityKind::ApolloComponent,
                    FactValue::Scalar {
                        value: sample.elapsed_ms,
                    },
                    ObservationQuality::Direct,
                    sample.observed_host_ns,
                    identity,
                );
                fact.expires_host_ns = sample.observed_host_ns.saturating_add(FACT_TTL_NS);
                if matches!(
                    self.runtime.ingest(&self.host_permit, fact, now_ns),
                    IngestDisposition::Inserted | IngestDisposition::Updated
                ) {
                    self.last_completed_cycle_ingested = sample.cycle;
                }
            }
        }
        // Poll only. The utility thread never runs synchronously on the
        // daemon hot loop and its result cannot mint predictive/causal credit.
        if let Some(result) = self.research_worker.poll(identity, now_ns, optional_safe) {
            let _ = self.runtime.record_research_completion(result, now_ns);
        }

        // Physical Source6: one original VM acquisition, one Direct receipt.
        // The caller's per-cycle effective pressure includes boosts and is
        // never an independent kernel label for prediction or Joint RSS/P.
        if let Some((tick_ns, sample_ns, sampled_at, generation, value)) =
            pressure_for_tick.filter(|(tick, _, sampled, generation, value)| {
                *tick == now_ns
                    && pressure == Some(*value)
                    && self
                        .last_host_pressure_sample
                        .is_none_or(|(prior, previous_generation)| {
                            *sampled > prior && *generation > previous_generation
                        })
            })
        {
            let mut fact = self.fact(
                HOST_SOURCE,
                DESC_PRESSURE,
                EntityId(1),
                EntityKind::Host,
                FactValue::Scalar { value },
                ObservationQuality::Direct,
                sample_ns,
                identity,
            );
            fact.expires_host_ns = sample_ns.saturating_add(FACT_TTL_NS);
            // A physical sample may arrive after the start of this long owner
            // tick. Issue the prospective forecast at the TRUE receipt time,
            // immediately before ingest, never at tick-start or sensor time.
            let issued_ns = issuance_clock().filter(|issued| {
                *issued >= tick_ns
                    && *issued >= sample_ns
                    && issued.saturating_sub(sample_ns) <= FACT_TTL_NS
            });
            if issued_ns.is_some_and(|issued| {
                matches!(
                    self.runtime.ingest(&self.host_permit, fact, issued),
                    IngestDisposition::Inserted | IngestDisposition::Updated
                )
            }) {
                accepted_pressure_receipt_ns = issued_ns;
                self.last_host_pressure_sample = Some((sampled_at, generation));
                self.pressure_new_this_tick = true;
            }
        }
        if let Some((tick_ns, sample_ns, sampled_at, busy)) =
            cpu_for_tick.filter(|(tick, _, sampled_at, _)| {
                *tick == now_ns
                    && self
                        .last_host_cpu_sample_at
                        .is_none_or(|last| *sampled_at > last)
            })
        {
            let mut fact = self.fact(
                HOST_SOURCE,
                DESC_HOST_CPU_BUSY,
                EntityId(1),
                EntityKind::Host,
                FactValue::Scalar { value: busy },
                ObservationQuality::Direct,
                sample_ns,
                identity,
            );
            // Preserve the sensor's acquisition time rather than assigning
            // this tick's timestamp to a cached Mach reading.
            fact.expires_host_ns = sample_ns.saturating_add(FACT_TTL_NS);
            // Like Source6 physical pressure, Mach CPU may enter Understanding
            // AFTER the owner tick began. Never issue a prequential forecast
            // at tick-start for a label the owner did not yet possess.
            let issued_ns = issuance_clock().filter(|issued| {
                *issued >= tick_ns
                    && *issued >= sample_ns
                    && issued.saturating_sub(sample_ns) < FACT_TTL_NS
            });
            if issued_ns.is_some_and(|issued| {
                matches!(
                    self.runtime.ingest(&self.host_permit, fact, issued),
                    IngestDisposition::Inserted | IngestDisposition::Updated
                )
            }) {
                accepted_cpu_receipt_ns = issued_ns;
                self.last_host_cpu_sample_at = Some(sampled_at);
            }
        }
        // cycle_p95_ms is a rolling percentile of 120 completed cycles,
        // already available in the self-model from begin_cycle. It is NOT an
        // independent Direct event per tick. Do not ingest it as a fact (even
        // Derived), because source status is per SourceId and a Derived
        // Host fact would downgrade legitimate Direct Mach host telemetry.
        // The existing NetworkFlow publisher already aggregates sender and
        // receiver throughput. Its sample is INFERRED, not a kernel-certified
        // path or application measurement. Keep it a separate Proxy source;
        // never let it borrow HOST_SOURCE's Direct grade or research permit.
        // Defer to the strict bounded ingest budget whenever process detail
        // is due. No additional socket read or network scan happens here.
        if optional_safe && !process_table_refreshed {
            if let Some(net) = world.network.filter(|sample| sample.sample_fresh) {
                let bps = net.traffic_bps as f64;
                if bps.is_finite() && bps <= 1e15 {
                    let fact = self.fact(
                        NETWORK_PROXY_SOURCE,
                        DESC_NETWORK_BYTES_PER_SEC,
                        EntityId(1),
                        EntityKind::Host,
                        FactValue::Scalar { value: bps },
                        ObservationQuality::Proxy,
                        now_ns,
                        identity,
                    );
                    let _ = self
                        .runtime
                        .ingest(&self.network_proxy_permit, fact, now_ns);
                }
            }
        }
        // This is a session revision from the existing WorldState owner. It
        // cannot identify the user UID or imply a grant for personal content.
        let session_fact = self.fact(
            SESSION_SOURCE,
            DESC_SESSION,
            EntityId(2),
            EntityKind::Session,
            FactValue::Count {
                value: world.identity.session_revision,
            },
            ObservationQuality::Derived,
            now_ns,
            identity,
        );
        let _ = self
            .runtime
            .ingest(&self.session_permit, session_fact, now_ns);
        // A kernel-owned /dev/console character device provides a bounded
        // technical session-presence signal. User identities and content are
        // never serialized into facts or IPC responses. Unknown stays absent.
        if console_observed {
            self.console_silence_reported = false;
            let fact = self.fact(
                CONSOLE_SOURCE,
                DESC_CONSOLE_SESSION,
                EntityId(2),
                EntityKind::Session,
                FactValue::State { value: 1 },
                ObservationQuality::Direct,
                now_ns,
                identity,
            );
            let _ = self.runtime.ingest(&self.console_permit, fact, now_ns);
        } else if self.console_uid.is_none() {
            // Withdraw old direct facts at the first confirmed absence, not
            // on every fast daemon tick while the user stays logged out.
            self.report_console_absence_once(now_ns);
        }

        // CapabilityGraph records installed/detected faculties, NOT connected
        // device identities. We only claim a direct boolean for Verified nodes.
        for (idx, node) in capabilities.snapshot().nodes.iter().enumerate().take(4) {
            if node.state != CapabilityState::Verified {
                continue;
            }
            let fact = self.fact(
                CAPABILITY_SOURCE,
                DESC_CAPABILITY,
                EntityId(10_000 + idx as u64),
                EntityKind::ResourcePool,
                FactValue::State { value: 1 },
                ObservationQuality::Direct,
                now_ns,
                identity,
            );
            let _ = self.runtime.ingest(&self.capability_permit, fact, now_ns);
        }
        let display_sample_due =
            optional_safe && now_ns.saturating_sub(self.last_display_ns) >= 5_000_000_000;
        if display_sample_due {
            self.last_display_ns = now_ns;
            self.ingest_displays(identity, now_ns);
        }
        let pending_joint = self.runtime.pending_joint_sample().is_some();
        let real_census_ns = census_observed_ns
            .filter(|census| process_table_refreshed && *census > 0 && *census <= now_ns);
        if let Some(real_census_ns) = real_census_ns {
            self.last_real_process_census_ns = Some(real_census_ns);
            // In the worst tick, 8 displays produce 17 facts, host/session/
            // console/capability at most 9, and each process up to 3.
            // With displays sampled, bound process detail to 2: 17+9+6=32.
            // Under pressure, avoid kernel identity probes and sorting;
            // keep inexpensive cached census metadata and report any gaps.
            if optional_safe {
                let budget = if display_sample_due {
                    2
                } else {
                    // Reserve one new host-CPU fact under MAX_INGEST_BATCH.
                    MAX_PROCESSES_PER_REFRESH - 1
                }
                // A preissued Joint slot reserves ONE separate native PID
                // acquisition in this same cycle. Do not spend that budget
                // once in general sampling and again in the Joint reader.
                .saturating_sub(usize::from(pending_joint));
                self.ingest_processes(
                    system,
                    now_ns,
                    identity,
                    workload,
                    budget,
                    pressure_age_verified && self.pressure_new_this_tick && !pending_joint,
                    true,
                );
            } else {
                // The real sysinfo denominator can stay >0 during protected
                // operation, while the native reader legitimately never ran.
                self.process_sampler.record_optional_denied_census();
            }
            self.runtime.set_source_census(
                PROCESS_SOURCE,
                system.processes().len().min(u32::MAX as usize) as u32,
                real_census_ns,
            );
        } else if optional_safe
            && now_ns > 0
            && now_ns.saturating_sub(self.last_cached_native_opportunity_ns)
                >= CACHED_NATIVE_SAMPLE_INTERVAL_NS
            && self.last_real_process_census_ns.is_some_and(|census| {
                now_ns >= census && now_ns - census <= MAX_CACHED_INVENTORY_AGE_NS
            })
        {
            // The existing sysinfo map supplies *candidate PIDs only*.
            // Every selected PID+birth and RSS is re-read from XNU and can
            // fail independently. No exits, denominator or fresh census are
            // inferred from this previously acquired list. Preserve ONE fair
            // non-anchor slot alongside Joint's separately reserved native
            // read, rather than silencing all other Source1 forecasts for
            // up to the full 8+8 Joint cohort.
            self.last_cached_native_opportunity_ns = now_ns;
            self.ingest_processes(
                system,
                now_ns,
                identity,
                workload,
                cached_native_source1_budget(pending_joint),
                pressure_age_verified && self.pressure_new_this_tick && !pending_joint,
                false,
            );
        }
        if let Some(age) = self.reserved_joint_probe_pressure_age(now_ns, optional_safe) {
            self.observe_reserved_joint_sample(
                identity,
                now_ns,
                started,
                age,
                apollo_engine::engine::proc_taskinfo::resident_memory_with_birth,
            );
        }
        // launchctl and PID-birth sampling happen in a separate bounded
        // utility thread. Only cached scoped rows enter this cycle.
        // Actual worker Begin/Terminal are drained BEFORE reading scan
        // inventory; no post-hoc reconstruction from a returned census.
        // A fast scan already finished before owner issuance remains a
        // DESCRIPTIVE receipt, never a prequential scored prediction.
        // A failed bounded send may hide a failed or censored worker job.
        // Invalidate the entire current technical cohort before consuming
        // surviving queued events, never infer a terminal from ServiceScan.
        self.runtime
            .report_technical_event_delivery_loss(self.launchd.take_event_losses());
        for _ in 0..4 {
            let Some(event) = self.launchd.poll_event() else {
                break;
            };
            // `now_ns` belongs to the earlier world sample. A worker can
            // begin AFTER that sample but BEFORE this event is drained.
            // Only a fresh independent host-monotonic receipt can be the
            // timestamp at which the owner actually preissues a forecast.
            let Some(owner_received_ns) = technical_owner_receipt_or_loss(
                &mut self.runtime,
                apollo_engine::engine::daemon_helpers::shared_host_monotonic_ns(),
            ) else {
                continue;
            };
            match event {
                ScanJobEvent::Began {
                    permit,
                    identity: origin,
                    attempt_sequence,
                    worker_began_ns,
                } => {
                    let _ = self.runtime.begin_technical_scan(
                        &permit,
                        origin,
                        attempt_sequence,
                        worker_began_ns,
                        owner_received_ns,
                    );
                }
                ScanJobEvent::Terminal {
                    permit,
                    identity: origin,
                    attempt_sequence,
                    worker_ended_ns,
                    failed,
                } => {
                    let _ = self.runtime.finish_technical_scan(
                        &permit,
                        origin,
                        attempt_sequence,
                        worker_ended_ns,
                        owner_received_ns,
                        failed,
                    );
                }
            }
        }
        // Worker and owner run concurrently: a loss might occur while the
        // normal bounded drain is processing an earlier event. Publish only
        // after this second check; an undrained future event is covered by a
        // subsequent counter check and chronological sequence-gap guard.
        self.runtime
            .report_technical_event_delivery_loss(self.launchd.take_event_losses());
        if let Some(scan) = self.launchd.poll() {
            self.accept_launchd_scan(scan, identity, now_ns);
        }
        if optional_safe && !process_table_refreshed && now_ns > 0 {
            // Bounded per-cycle drain: 32 scanned jobs fit within the 5s
            // observation age budget at ~300ms ticks, even with skipped
            // process-refresh cycles. Never invoke launchctl on this path.
            for _ in 0..MAX_SERVICES_PER_TICK {
                if self.launchd_pending.is_empty() {
                    break;
                }
                self.ingest_one_launchd_service(identity, now_ns);
            }
        }
        if optional_safe
            && self.launchd.supported()
            && now_ns > 0
            && now_ns.saturating_sub(self.last_launchd_request_ns) >= SERVICE_REFRESH_NS
            && self
                .launchd
                .request(identity, now_ns, self.launchd_permit.clone())
        {
            self.last_launchd_request_ns = now_ns;
        }
        self.runtime.record_own_resources(
            process_table_refreshed
                .then(|| {
                    system
                        .process(sysinfo::Pid::from_u32(std::process::id()))
                        .map(|p| p.memory())
                })
                .flatten(),
            process_table_refreshed
                .then(|| {
                    system
                        .process(sysinfo::Pid::from_u32(std::process::id()))
                        .map(|p| p.cpu_usage())
                })
                .flatten(),
            now_ns,
        );
        self.current = if let Some(physical_ns) = self
            .latest_native_process_sample_ns
            .into_iter()
            .chain(accepted_pressure_receipt_ns)
            .chain(accepted_cpu_receipt_ns)
            .filter(|stamp| *stamp > now_ns)
            .max()
        {
            // Retirement uses the physically later acquisition clock, but
            // the world-sample watermark remains the ORIGINAL owner tick.
            // Neither native RSS nor a newly receipted physical host pressure
            // or CPU fact may re-stamp cached world data. A pending prospective
            // forecast still needs to be visible at its TRUE issue time.
            self.runtime.publish_owner_only(physical_ns, now_ns)
        } else {
            self.runtime.publish_cycle(now_ns)
        };
        if now_ns > 0
            && world.identity.daemon_epoch > 0
            && self.current.watermark_ns == now_ns
            && self.current.identity.world.daemon_epoch == world.identity.daemon_epoch
            && self.current.identity.world.revision == world.identity.revision
        {
            // Only an accepted fresh world tick can advance observation time.
            // An aborted begin_cycle returns BEFORE reaching this statement.
            self.last_world_sample_host_ns = Some(now_ns);
            self.last_world_sample_daemon_epoch = Some(world.identity.daemon_epoch);
        } else {
            self.last_world_sample_host_ns = None;
            self.last_world_sample_daemon_epoch = None;
        }
        apollo_engine::engine::machine_understanding::publish_view(Arc::clone(&self.current));
        if optional_safe && now_ns.saturating_sub(self.last_research_ns) >= 60_000_000_000 {
            self.last_research_ns = now_ns;
            if let Some(gap) = GapDetector::observe(&self.current) {
                // The same independently scored technical gap can also
                // start a *prospective* read-only method comparison. It is
                // fed by future authenticated Direct samples, not this
                // synthetic utility worker's output or a new sensor.
                if gap == apollo_engine::engine::machine_understanding::CoverageGap::LowPredictiveSupport
                    && self.runtime.investigate_underperforming_forecast(now_ns) {
                        self.current = self.runtime.publish_cycle(now_ns);
                        apollo_engine::engine::machine_understanding::publish_view(Arc::clone(&self.current));
                    }
                if let Ok(job) = ExpansionPlanner::propose(gap, &self.current, now_ns) {
                    // The proposal is from a fresh direct claim. Permit
                    // authentication happens in runtime ingestion; recheck
                    // current producer provenance before utility submission.
                    let authorized = self.runtime.is_current_direct_producer(
                        job.source,
                        job.source_generation,
                        &job.manifest.inputs,
                    );
                    let _ = self
                        .research_worker
                        .submit(job, identity, now_ns, authorized);
                }
            }
        }
        if optional_safe && now_ns.saturating_sub(self.last_persist_ns) >= PERSIST_INTERVAL_NS {
            self.last_persist_ns = now_ns;
            if let Some(writer) = &self.writer {
                let checkpoint = MachineUnderstandingCheckpoint::capture(&self.runtime);
                match writer.try_send(checkpoint) {
                    Ok(()) | Err(TrySendError::Full(_)) => {}
                    Err(TrySendError::Disconnected(_)) => self.writer = None,
                }
            }
        }
        // Include the graph snapshot, query publication and optional
        // checkpoint submission. The next snapshot reports this completed
        // cycle's actual cost instead of an artificially truncated duration.
        self.runtime.record_own_cycle_us(
            started.elapsed().as_micros().min(u128::from(u64::MAX)) as u64,
            now_ns,
        );
        Arc::clone(&self.current)
    }

    /// One bounded native RSS retry may use the ORIGINAL authenticated VM
    /// sample across adjacent owner ticks. A new Source6 generation is NOT
    /// needed and must never be fabricated merely to enable this retry.
    /// The final join rechecks the physical RSS acquisition, identity and
    /// exact original pressure age before accepting the future outcome.
    fn reserved_joint_probe_pressure_age(
        &self,
        now_ns: u64,
        optional_safe: bool,
    ) -> Option<std::time::Duration> {
        optional_safe
            .then(|| self.runtime.eligible_reserved_joint_pressure_age_ns(now_ns))
            .flatten()
            .map(std::time::Duration::from_nanos)
    }

    fn renew_sources(&mut self, identity: UnderstandingIdentity) {
        // New owner/source generation must re-evaluate missing producers even
        // when the previous generation was already reported silent.
        self.console_silence_reported = false;
        self.display_silence_reported = false;
        self.process_generation = self.process_generation.saturating_add(1);
        self.host_generation = self.host_generation.saturating_add(1);
        self.session_generation = self.session_generation.saturating_add(1);
        self.capability_generation = self.capability_generation.saturating_add(1);
        self.display_generation = self.display_generation.saturating_add(1);
        self.console_generation = self.console_generation.saturating_add(1);
        self.network_proxy_generation = self.network_proxy_generation.saturating_add(1);
        self.process_sequence = 0;
        self.host_sequence = 0;
        self.session_sequence = 0;
        self.capability_sequence = 0;
        self.display_sequence = 0;
        self.console_sequence = 0;
        self.network_proxy_sequence = 0;
        self.launchd_sequence = 0;
        self.launchd_generation = self.launchd_generation.saturating_add(1);
        self.last_launchd_request_ns = 0;
        let consent = identity.consent_revision;
        // Renewal is called after advance updates the runtime identity. The
        // handles are scoped to that owner's current context/permissions.
        self.process_permit = self
            .runtime
            .authorize_source(
                PROCESS_SOURCE,
                self.process_generation,
                consent,
                &[DESC_PROCESS_MEMORY, DESC_PROCESS_CPU, DESC_PARENT],
                true,
            )
            .expect("process source renewal");
        self.host_permit = self
            .runtime
            .authorize_source(
                HOST_SOURCE,
                self.host_generation,
                consent,
                &[
                    DESC_PRESSURE,
                    DESC_APOLLO_CYCLE,
                    DESC_APOLLO_CYCLE_ELAPSED,
                    DESC_HOST_CPU_BUSY,
                ],
                true,
            )
            .expect("host telemetry renewal");
        self.session_permit = self
            .runtime
            .authorize_source(
                SESSION_SOURCE,
                self.session_generation,
                consent,
                &[DESC_SESSION],
                false,
            )
            .expect("session source renewal");
        self.capability_permit = self
            .runtime
            .authorize_source(
                CAPABILITY_SOURCE,
                self.capability_generation,
                consent,
                &[DESC_CAPABILITY],
                true,
            )
            .expect("capability source renewal");
        self.display_permit = self
            .runtime
            .authorize_source(
                DISPLAY_SOURCE,
                self.display_generation,
                consent,
                &[DESC_CAPABILITY, DESC_DISPLAY_ATTACHED, DESC_DISPLAY_COUNT],
                true,
            )
            .expect("display source renewal");
        self.console_permit = self
            .runtime
            .authorize_source(
                CONSOLE_SOURCE,
                self.console_generation,
                consent,
                &[DESC_CONSOLE_SESSION],
                true,
            )
            .expect("console source renewal");
        self.network_proxy_permit = self
            .runtime
            .authorize_source(
                NETWORK_PROXY_SOURCE,
                self.network_proxy_generation,
                consent,
                &[DESC_NETWORK_BYTES_PER_SEC],
                false,
            )
            .expect("network proxy source renewal");
        self.launchd_permit = self
            .runtime
            .authorize_source(
                LAUNCHD_SOURCE,
                self.launchd_generation,
                consent,
                &[DESC_LAUNCHD_RUNNING],
                true,
            )
            .expect("launchd source renewal");
        if !self.launchd.supported() {
            self.runtime
                .mark_unavailable_source(LAUNCHD_SOURCE, SourceStatus::Unsupported);
        }
        self.display_ids.clear();
        self.process_instances.clear();
        self.process_sampler.reset_scope();
        self.last_process_sampling_workload = None;
    }

    fn ingest_displays(&mut self, identity: UnderstandingIdentity, now_ns: u64) {
        let Some(ids) = cg_display::active_display_ids() else {
            self.report_display_absence_once(now_ns);
            return;
        };
        self.display_silence_reported = false;
        if ids != self.display_ids {
            // A topology change removes old live identities; history is
            // retained, and no previous display token can be reused as proof.
            self.display_generation = self.display_generation.saturating_add(1);
            self.display_sequence = 0;
            self.display_permit = self
                .runtime
                .authorize_source(
                    DISPLAY_SOURCE,
                    self.display_generation,
                    identity.consent_revision,
                    &[DESC_CAPABILITY, DESC_DISPLAY_ATTACHED, DESC_DISPLAY_COUNT],
                    true,
                )
                .expect("display topology renewal");
            self.display_ids = ids.clone();
        }
        let count = self.fact(
            DISPLAY_SOURCE,
            DESC_DISPLAY_COUNT,
            EntityId(1),
            EntityKind::Host,
            FactValue::Count {
                value: ids.len() as u64,
            },
            ObservationQuality::Direct,
            now_ns,
            identity,
        );
        let _ = self.runtime.ingest(&self.display_permit, count, now_ns);
        for display_id in ids.into_iter().take(8) {
            let entity = EntityId(
                0xD150_0000_0000_0000
                    | ((self.display_generation & 0x000f_ffff) << 32)
                    | u64::from(display_id),
            );
            let present = self.fact(
                DISPLAY_SOURCE,
                DESC_CAPABILITY,
                entity,
                EntityKind::Device,
                FactValue::State { value: 1 },
                ObservationQuality::Direct,
                now_ns,
                identity,
            );
            let _ = self.runtime.ingest(&self.display_permit, present, now_ns);
            if self.runtime.has_live_entity(EntityId(1)) {
                let relation = self.fact(
                    DISPLAY_SOURCE,
                    DESC_DISPLAY_ATTACHED,
                    EntityId(1),
                    EntityKind::Host,
                    FactValue::Relation {
                        target: entity,
                        relation: RelationKind::AttachedTo,
                    },
                    ObservationQuality::Direct,
                    now_ns,
                    identity,
                );
                let _ = self.runtime.ingest(&self.display_permit, relation, now_ns);
            }
        }
    }

    /// Idempotent for a continuous absence interval; avoids O(facts + nodes)
    /// reconciliation in every normal daemon cycle on a headless console.
    /// Only a valid observation or source-generation renewal rearms it.
    fn report_console_absence_once(&mut self, now_ns: u64) -> bool {
        if self.console_silence_reported {
            return false;
        }
        self.runtime.mark_producer_silent(CONSOLE_SOURCE, now_ns);
        self.console_silence_reported = true;
        true
    }

    fn report_display_absence_once(&mut self, now_ns: u64) -> bool {
        if self.display_silence_reported {
            return false;
        }
        self.runtime.mark_producer_silent(DISPLAY_SOURCE, now_ns);
        self.display_silence_reported = true;
        true
    }

    #[allow(clippy::too_many_arguments)]
    fn ingest_processes(
        &mut self,
        system: &System,
        now_ns: u64,
        identity: UnderstandingIdentity,
        workload: WorkloadClass,
        budget: usize,
        pressure_age_verified: bool,
        real_census: bool,
    ) {
        let exited = self
            .process_instances
            .iter()
            .filter_map(|(&pid, &entity)| {
                real_census
                    .then(|| {
                        system
                            .process(sysinfo::Pid::from_u32(pid))
                            .is_none()
                            .then_some((pid, entity))
                    })
                    .flatten()
            })
            .collect::<Vec<_>>();
        for (pid, entity) in exited {
            self.runtime
                .invalidate_entity(PROCESS_SOURCE, entity, now_ns);
            self.process_instances.remove(&pid);
        }
        let mut processes: Vec<_> = system.processes().iter().collect();
        processes.sort_unstable_by_key(|(pid, _)| pid.as_u32());
        if processes.is_empty() {
            return;
        }
        let scope = ProcessSamplingScope {
            source_generation: self.process_generation,
            workload_id: identity.world.workload_id,
            context_revision: identity.context_revision,
            workload,
        };
        let reserved_pid = (!real_census)
            .then(|| self.runtime.pending_joint_sample())
            .flatten()
            .and_then(|window| self.process_sampler.anchored_pid(window.process));
        let (selected_indices, next_offset) = if real_census {
            self.process_sampler.choose(
                processes.len(),
                self.process_offset,
                budget,
                now_ns,
                scope,
                |index| processes[index].0.as_u32(),
            )
        } else if let Some(pid) = reserved_pid {
            self.process_sampler.choose_cached_excluding_pid(
                processes.len(),
                self.process_offset,
                budget,
                now_ns,
                scope,
                pid,
                |index| processes[index].0.as_u32(),
            )
        } else {
            self.process_sampler.choose_cached(
                processes.len(),
                self.process_offset,
                budget,
                now_ns,
                scope,
                |index| processes[index].0.as_u32(),
            )
        };
        // Fixed number of kernel identity probes per actual collector refresh.
        // A skipped refresh never means a process exited.
        for index in selected_indices {
            let &(pid, process) = &processes[index];
            let pid = pid.as_u32();
            self.process_sampler.record_pid_probe();
            let Some(kernel_identity) = ProcessIdentity::from_pid(pid) else {
                self.process_sampler.record_native_read_failure();
                continue;
            };
            if kernel_identity.start_sec == 0
                || kernel_identity.start_sec.abs_diff(process.start_time()) > 1
            {
                self.process_sampler.record_native_read_failure();
                continue;
            }
            self.process_sampler.record_kernel_birth();
            let Some(entity) = process_instance_id_precise(
                identity.world.daemon_epoch,
                pid,
                kernel_identity.start_sec,
                kernel_identity.start_usec,
            ) else {
                continue;
            };
            if !self.process_instances.contains_key(&pid)
                && self.process_instances.len() >= MAX_TRACKED_PROCESS_IDENTITIES
            {
                // The runtime graph is capped at the same number of nodes.
                // Keep the partial census rather than accumulating unbounded
                // PID tracking state or pretending this process was verified.
                continue;
            }
            if let Some(previous) = self.process_instances.insert(pid, entity) {
                if previous != entity {
                    self.runtime
                        .invalidate_entity(PROCESS_SOURCE, previous, now_ns);
                }
            }
            // sysinfo refreshed its table earlier in this daemon cycle. Its
            // cached RSS is not a reading from this current owner clock.
            // Query the bounded native kernel path for this selected PID and
            // verify the birth again before admitting a prospective label.
            let rss_read_start = Instant::now();
            let native_rss = apollo_engine::engine::proc_taskinfo::resident_memory_with_birth(pid);
            let rss_read_duration = rss_read_start.elapsed();
            // This clock is captured AFTER native acquisition; it is never
            // a tick-start timestamp copied onto a later physical reading.
            let acquired_ns = apollo_engine::engine::daemon_helpers::shared_host_monotonic_ns();
            if let Some((_, _, bytes)) = native_rss
                .filter(|(sec, usec, _)| {
                    *sec == kernel_identity.start_sec
                        && *usec == kernel_identity.start_usec
                        && rss_read_duration <= std::time::Duration::from_millis(5)
                })
                .filter(|_| {
                    acquired_ns.is_some_and(|stamp| {
                        stamp >= now_ns && stamp.saturating_sub(now_ns) <= 2_000_000_000
                    })
                })
            {
                let sampled_ns = acquired_ns.expect("validated physical acquisition");
                self.process_sampler.record_native_rss();
                let rss = self.fact(
                    PROCESS_SOURCE,
                    DESC_PROCESS_MEMORY,
                    entity,
                    EntityKind::ProcessInstance,
                    FactValue::Count { value: bytes },
                    ObservationQuality::Direct,
                    sampled_ns,
                    identity,
                );
                let accepted = matches!(
                    self.runtime.ingest(&self.process_permit, rss, sampled_ns),
                    IngestDisposition::Inserted | IngestDisposition::Updated
                );
                self.process_sampler.record_direct_rss(accepted);
                if accepted {
                    self.latest_native_process_sample_ns = Some(
                        self.latest_native_process_sample_ns
                            .unwrap_or(0)
                            .max(sampled_ns),
                    );
                    // An identity probe alone is NOT a verified RSS anchor.
                    // Pin only after a real native Direct fact was accepted,
                    // so an inaccessible PID cannot starve Joint for 64 polls.
                    self.process_sampler.verified_identity(pid, entity, now_ns);
                    if pressure_age_verified
                        && self
                            .last_host_pressure_sample
                            .is_some_and(|(sampled_at, _)| {
                                sampled_at.elapsed() <= JOINT_PRESSURE_MAX_AGE
                            })
                        && self.process_sampler.verified_anchor_at(now_ns) == Some(entity)
                    {
                        let _ = self.runtime.observe_joint_resources(entity, sampled_ns);
                    }
                    // Sampling opportunity identity was the original owner
                    // tick. Retain that check for Joint, then renew anchor
                    // freshness ONLY from the accepted physical RSS clock.
                    // A native failure never prolongs a missing process.
                    // A fresh census may already have sampled the pinned
                    // process inside its PREISSUED Joint window. Consume that
                    // first valid native RSS immediately: reading all fair
                    // slots before a second reserved syscall can expire the
                    // original independent 500ms VM pressure receipt.
                    // The next planned slot changes on success, preventing a
                    // second label or probe for this same physical pair.
                    let _ = self.consume_preissued_joint_from_census(entity, now_ns, sampled_ns);
                    self.process_sampler.refresh_anchor(entity, sampled_ns);
                }
            } else {
                self.process_sampler.record_native_read_failure();
            }
            // sysinfo::Process::cpu_usage() belongs to the earlier table
            // refresh, not this PID+birth-verified native RSS acquisition.
            // It has no trustworthy physical interval/receipt here. Abstain
            // instead of re-stamping the cached percentage as new Direct CPU.
            if let Some(parent_id) = process
                .parent()
                .filter(|parent| kernel_identity.current_parent_pid() == Some(parent.as_u32()))
                .and_then(|parent| {
                    ProcessIdentity::from_pid(parent.as_u32()).and_then(|observed| {
                        process_instance_id_precise(
                            identity.world.daemon_epoch,
                            observed.pid,
                            observed.start_sec,
                            observed.start_usec,
                        )
                    })
                })
                .filter(|id| self.runtime.has_live_entity(*id))
            {
                let parent = self.fact(
                    PROCESS_SOURCE,
                    DESC_PARENT,
                    parent_id,
                    EntityKind::ProcessInstance,
                    FactValue::Relation {
                        target: entity,
                        relation: RelationKind::ParentOf,
                    },
                    ObservationQuality::Direct,
                    now_ns,
                    identity,
                );
                let _ = self.runtime.ingest(&self.process_permit, parent, now_ns);
            }
        }
        self.process_offset = next_offset;
    }

    /// Consume only a native Direct RSS fact already admitted by the exact
    /// PID+birth-verified census path. The original Source6 pressure stays
    /// independently authenticated and must belong to the same frozen
    /// prospective window; this method cannot acquire, restamp or rescore it.
    fn consume_preissued_joint_from_census(
        &mut self,
        process: EntityId,
        owner_ns: u64,
        acquired_ns: u64,
    ) -> bool {
        self.runtime
            .pending_joint_sample()
            .is_some_and(|window| window.process == process && window.contains(acquired_ns))
            && self.process_sampler.verified_anchor_at(owner_ns) == Some(process)
            && self
                .runtime
                .eligible_reserved_joint_pressure_age_ns(acquired_ns)
                .is_some()
            && self.runtime.observe_joint_resources(process, acquired_ns)
    }

    fn observe_reserved_joint_sample(
        &mut self,
        identity: UnderstandingIdentity,
        now_ns: u64,
        tick_started: Instant,
        pressure_age: std::time::Duration,
        read_rss: impl FnOnce(u32) -> Option<(u64, u64, u64)>,
    ) -> bool {
        self.observe_reserved_joint_sample_with_clock(
            identity,
            now_ns,
            tick_started,
            pressure_age,
            read_rss,
            apollo_engine::engine::daemon_helpers::shared_host_monotonic_ns,
        )
    }

    /// Clock injection is test-only capability. In production the caller
    /// passes the actual shared XNU monotonic clock read AFTER acquisition.
    fn observe_reserved_joint_sample_with_clock(
        &mut self,
        identity: UnderstandingIdentity,
        now_ns: u64,
        tick_started: Instant,
        pressure_age: std::time::Duration,
        read_rss: impl FnOnce(u32) -> Option<(u64, u64, u64)>,
        read_acquisition_clock: impl FnOnce() -> Option<u64>,
    ) -> bool {
        let Some(slot) = self
            .runtime
            .pending_joint_sample()
            .filter(|slot| slot.contains(now_ns))
        else {
            return false;
        };
        if pressure_age.saturating_add(tick_started.elapsed()) > JOINT_PRESSURE_MAX_AGE {
            return false;
        }
        let Some(pid) = self.process_sampler.anchored_pid(slot.process) else {
            return false;
        };
        // The native syscall has its OWN 5ms bound. Time already spent in
        // unrelated parts of this owner tick is not a slow RSS acquisition.
        let native_started = Instant::now();
        let sampled = read_rss(pid);
        let native_elapsed = native_started.elapsed();
        let Some((sec, usec, bytes)) = sampled else {
            self.process_sampler.record_native_read_failure();
            return false;
        };
        let Some(sampled_ns) = read_acquisition_clock() else {
            self.process_sampler.record_native_read_failure();
            return false;
        };
        if process_instance_id_precise(identity.world.daemon_epoch, pid, sec, usec)
            != Some(slot.process)
        {
            self.runtime
                .invalidate_entity(PROCESS_SOURCE, slot.process, now_ns);
            self.process_sampler.reset_scope();
            return false;
        }
        // Never timestamp a slow read back inside a window it missed.
        let elapsed = tick_started.elapsed();
        if sampled_ns < now_ns
            || sampled_ns.saturating_sub(now_ns) > 2_000_000_000
            || native_elapsed > std::time::Duration::from_millis(5)
            || !slot.contains(sampled_ns)
            || pressure_age.saturating_add(elapsed) > JOINT_PRESSURE_MAX_AGE
        {
            self.process_sampler.record_native_read_failure();
            return false;
        }
        let rss = self.fact(
            PROCESS_SOURCE,
            DESC_PROCESS_MEMORY,
            slot.process,
            EntityKind::ProcessInstance,
            FactValue::Count { value: bytes },
            ObservationQuality::Direct,
            sampled_ns,
            identity,
        );
        if !matches!(
            self.runtime.ingest(&self.process_permit, rss, sampled_ns),
            IngestDisposition::Inserted | IngestDisposition::Updated
        ) {
            self.process_sampler.record_direct_rss(false);
            return false;
        }
        self.process_sampler.record_native_rss();
        self.process_sampler.record_direct_rss(true);
        self.latest_native_process_sample_ns = Some(
            self.latest_native_process_sample_ns
                .unwrap_or(0)
                .max(sampled_ns),
        );
        self.process_sampler
            .refresh_anchor(slot.process, sampled_ns);
        self.runtime
            .observe_joint_resources(slot.process, sampled_ns)
    }

    /// Do not wake for a missing/recycled anchor or for an expired slot.
    pub fn joint_sample_wait(&self, now_ns: u64) -> Option<std::time::Duration> {
        let slot = self.runtime.pending_joint_sample()?;
        self.process_sampler.anchored_pid(slot.process)?;
        if now_ns == 0 || !(now_ns <= slot.target_ns() || slot.contains(now_ns)) {
            return None;
        }
        let remaining = slot.remaining_window_ns(now_ns)?;
        // Acquire Source6 at the START of the frozen physical window, not
        // its midpoint. Sense/Reason and process checks precede the later
        // native RSS read; waking at target could make that read arrive
        // after target+400ms even if both syscalls were individually fast.
        // Do not wake before the lower bound: a Source6 fact acquired there
        // would be outside the same prospective outcome window.
        if now_ns < slot.earliest_ns() {
            Some(
                std::time::Duration::from_nanos(slot.earliest_ns() - now_ns)
                    .min(std::time::Duration::from_nanos(remaining))
                    .max(std::time::Duration::from_micros(100)),
            )
        } else {
            // Once inside the window, bound the next wait by its ORIGINAL
            // deadline rather than letting the normal 100ms minimum miss it.
            Some(
                std::time::Duration::from_millis(100)
                    .min(std::time::Duration::from_nanos(remaining))
                    .max(std::time::Duration::from_micros(100)),
            )
        }
    }

    fn ingest_one_launchd_service(&mut self, identity: UnderstandingIdentity, now_ns: u64) {
        let Some(job) = self.launchd_pending.pop_front() else {
            return;
        };
        if job.observed_ns == 0
            || job.observed_ns > now_ns
            || now_ns.saturating_sub(job.observed_ns) > FACT_TTL_NS
            || !job.observed_identity.shares_live_scope(&identity)
            || job.observed_identity.world.workload_id != identity.world.workload_id
        {
            return;
        }
        let Some(current) = ProcessIdentity::from_pid(job.pid) else {
            return;
        };
        if current.start_sec != job.birth_sec || current.start_usec != job.birth_usec {
            return; // PID reused between launchctl and ingestion
        }
        let mut hash = 0xcbf29ce484222325_u64;
        for byte in identity
            .world
            .daemon_epoch
            .to_le_bytes()
            .into_iter()
            .chain(job.pid.to_le_bytes())
            .chain(job.birth_sec.to_le_bytes())
            .chain(job.birth_usec.to_le_bytes())
            .chain(job.label.bytes())
        {
            hash = (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3);
        }
        let entity = EntityId(0x5000_0000_0000_0000 | (hash & 0x0fff_ffff_ffff_ffff));
        let mut fact = self.fact(
            LAUNCHD_SOURCE,
            DESC_LAUNCHD_RUNNING,
            entity,
            EntityKind::ServiceProcess,
            FactValue::State { value: 1 },
            ObservationQuality::Direct,
            job.observed_ns,
            job.observed_identity,
        );
        fact.expires_host_ns = job.observed_ns.saturating_add(SERVICE_TTL_NS);
        if matches!(
            self.runtime.ingest(&self.launchd_permit, fact, now_ns),
            apollo_engine::engine::machine_understanding::IngestDisposition::Inserted
                | apollo_engine::engine::machine_understanding::IngestDisposition::Updated
        ) {
            let _ = self
                .runtime
                .annotate_service(LAUNCHD_SOURCE, entity, job.label, now_ns);
            self.runtime.mark_partial_source(LAUNCHD_SOURCE, now_ns);
        }
    }

    /// Every queued collector result, INCLUDING a failed scan, must be bound
    /// to this exact world/console owner and request window before it can
    /// change any source facts, pending jobs or census. A failed OLD scan
    /// cannot retire a renewed source in another console/world generation.
    fn accept_launchd_scan(
        &mut self,
        scan: ServiceScan,
        identity: UnderstandingIdentity,
        now_ns: u64,
    ) {
        if now_ns == 0
            || scan.requested_ns == 0
            || scan.requested_ns > now_ns
            || now_ns.saturating_sub(scan.requested_ns) > SERVICE_REFRESH_NS
            || !scan.identity.shares_live_scope(&identity)
            || scan.identity.world.workload_id != identity.world.workload_id
        {
            return;
        }
        if scan.failed {
            self.launchd_pending.clear();
            self.runtime.mark_producer_silent(LAUNCHD_SOURCE, now_ns);
            return;
        }
        if scan.sampled_ns == 0
            || scan.sampled_ns > now_ns
            || now_ns.saturating_sub(scan.sampled_ns) > FACT_TTL_NS
            || scan.expected_running == 0 && !scan.jobs.is_empty()
        {
            return;
        }
        // An authenticated, successfully sampled empty bootstrap namespace
        // proves ONLY a bounded zero census, not zero services system-wide.
        // Retire prior 'running' Direct facts immediately; preserve the new
        // zero/zero census separately without manufacturing a fact or a
        // Partial source-grade.
        if scan.expected_running == 0 {
            self.launchd_pending.clear();
            self.runtime.mark_producer_silent(LAUNCHD_SOURCE, now_ns);
            self.runtime
                .set_source_census(LAUNCHD_SOURCE, 0, scan.sampled_ns);
            return;
        }
        self.launchd_pending = scan.jobs.into_iter().collect();
        self.runtime
            .set_source_census(LAUNCHD_SOURCE, scan.expected_running, scan.sampled_ns);
        // A census/queued PID does not attest an actual service instance.
        // Only a subsequently ingested Direct sample may set Partial.
    }

    #[allow(clippy::too_many_arguments)]
    fn fact(
        &mut self,
        source: SourceId,
        descriptor: DescriptorId,
        entity: EntityId,
        entity_kind: EntityKind,
        value: FactValue,
        quality: ObservationQuality,
        now_ns: u64,
        identity: UnderstandingIdentity,
    ) -> MachineFact {
        let (sequence, generation) = match source {
            PROCESS_SOURCE => (&mut self.process_sequence, self.process_generation),
            HOST_SOURCE => (&mut self.host_sequence, self.host_generation),
            SESSION_SOURCE => (&mut self.session_sequence, self.session_generation),
            CONSOLE_SOURCE => (&mut self.console_sequence, self.console_generation),
            NETWORK_PROXY_SOURCE => (
                &mut self.network_proxy_sequence,
                self.network_proxy_generation,
            ),
            LAUNCHD_SOURCE => (&mut self.launchd_sequence, self.launchd_generation),
            DISPLAY_SOURCE => (&mut self.display_sequence, self.display_generation),
            _ => (&mut self.capability_sequence, self.capability_generation),
        };
        *sequence = sequence.saturating_add(1);
        let source_counter = u64::from(source.0) << 56;
        MachineFact {
            id: FactId(source_counter | (*sequence & 0x00ff_ffff_ffff_ffff)),
            identity,
            entity,
            entity_kind,
            descriptor,
            source,
            source_generation: generation,
            sequence: *sequence,
            observed_host_ns: now_ns,
            expires_host_ns: now_ns.saturating_add(FACT_TTL_NS),
            value: Some(value),
            quality,
            confidence: 1.0,
            evidence: None,
        }
    }

    pub fn projection(&self) -> UnderstandingProjection {
        self.current.projection.clone()
    }

    pub fn health(
        &self,
    ) -> apollo_engine::engine::machine_understanding::MachineUnderstandingHealth {
        let mut result =
            apollo_engine::engine::machine_understanding::MachineUnderstandingHealth::from_snapshot(
                &self.current,
            );
        result.process_sampling = self.process_sampler.stats();
        // Preserve immutable sampled-world provenance through owner-only
        // publications; even a metadata-only expiry cannot authenticate a
        // new world observation. Unknown/old samples stay unknown/old.
        if let (Some(observed_ns), Some(epoch)) = (
            self.last_world_sample_host_ns,
            self.last_world_sample_daemon_epoch,
        ) {
            if observed_ns > 0
                && epoch > 0
                && self.current.identity.world.daemon_epoch == epoch
                && self.current.watermark_ns >= observed_ns
            {
                result.model_watermark_host_ns = Some(observed_ns);
                result.model_daemon_epoch = Some(epoch);
            }
        }
        let research = self.research_worker.counters();
        result.research_submitted = research.submitted;
        result.research_completed = research.completed;
        result.research_rejected = research.rejected;
        result.research_cancelled = research.cancelled;
        result
    }

    /// The only production path to observational Active. Run AFTER the RSI
    /// owner has settled its generation and admit gates for this cycle. A
    /// verified forecast never bypasses the committed GenerationStore owner.
    /// Bundle I/O/digest and expensive deserialization stay on a utility
    /// worker, never this hot daemon cycle.
    pub fn admit_ready_from_owner(
        &mut self,
        store: &GenerationStore,
        rsi_generation: GenerationId,
        cognitive_generation: GenerationId,
        now_ns: u64,
    ) -> usize {
        let mut admitted = 0;
        if let Some(result) = self.admission_worker.poll() {
            if result.rsi == rsi_generation
                && result.cognitive == cognitive_generation
                && store.active_generation() == rsi_generation
            {
                for receipt in result.receipts {
                    if self
                        .runtime
                        .apply_observational_receipt(receipt, rsi_generation, now_ns)
                    {
                        admitted += 1;
                    }
                }
            }
        }
        // A broken/corrupt owner is not hammered with repeated disk reads.
        // Canary stays unauthorised until a fresh, bounded verification passes.
        if now_ns > 0 && now_ns.saturating_sub(self.last_admission_request_ns) >= 30_000_000_000 {
            let proposals = self.runtime.ready_observational_proposals(now_ns);
            if !proposals.is_empty()
                && self.admission_worker.submit(
                    store.admission_root().to_path_buf(),
                    rsi_generation,
                    cognitive_generation,
                    proposals,
                )
            {
                self.last_admission_request_ns = now_ns;
            }
        }
        if admitted > 0 {
            self.republish_owner_only(now_ns);
        }
        admitted
    }

    /// Rollback/RSI mutation fences the complete observational authority even
    /// if an old snapshot is still available to a simultaneous query.
    pub fn reconcile_owner(&mut self, rsi_generation: GenerationId, now_ns: u64) -> bool {
        let retired = self.runtime.reconcile_observational_owner(rsi_generation);
        if retired {
            self.republish_owner_only(now_ns);
        }
        retired
    }

    /// Owner-only publication may retire expired observations and modify
    /// authorization metadata; it cannot renew their observed-world timestamp.
    fn republish_owner_only(&mut self, now_ns: u64) {
        // Time passed at *publication* must retire expired facts before
        // composing the new view, but is NOT a new accepted world sample.
        // Preserve the sampled-world watermark exposed to every reader;
        // otherwise the fresh administrative timestamp would make stale
        // Inventory/coverage appear freshly observed.
        let sampled_world_ns = self
            .last_world_sample_host_ns
            .filter(|sampled| {
                *sampled > 0
                    && self.last_world_sample_daemon_epoch
                        == Some(self.current.identity.world.daemon_epoch)
            })
            .unwrap_or(0);
        // The runtime and daemon must expose the SAME Arc/watermark. A local
        // Arc::make_mut would leave runtime.published with a newly invented
        // world-sample timestamp and permit stale internal query consumers.
        self.current = self.runtime.publish_owner_only(now_ns, sampled_world_ns);
        apollo_engine::engine::machine_understanding::publish_view(Arc::clone(&self.current));
    }
}

fn understanding_identity(world: &WorldStateSnapshot) -> UnderstandingIdentity {
    let mut identity = UnderstandingIdentity::new(world.identity);
    identity.topology_revision = world.identity.capability_revision;
    identity.context_revision = world.identity.session_revision;
    // Only a built-in technical producer is admitted. No personal grants.
    identity.consent_revision = 1;
    identity
}

/// Only the ownership of the OS character device is consulted. A missing
/// node, symlink or root-owned login screen cannot establish an authenticated
/// interactive user session; none of the UID bits leave this adapter.
#[cfg(unix)]
fn read_console_uid() -> Option<u32> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    let metadata = std::fs::symlink_metadata("/dev/console").ok()?;
    if !metadata.file_type().is_char_device() {
        return None;
    }
    let uid = metadata.uid();
    (uid != 0).then_some(uid)
}

#[cfg(not(unix))]
fn read_console_uid() -> Option<u32> {
    None
}

pub fn workload_class(name: Option<&str>) -> WorkloadClass {
    let Some(name) = name else {
        return WorkloadClass::Unknown;
    };
    let name = name.to_ascii_lowercase();
    if name.contains("cargo")
        || name.contains("rustc")
        || name.contains("xcode")
        || name.contains("compile")
    {
        WorkloadClass::Compiling
    } else if name.contains("brave")
        || name.contains("chrome")
        || name.contains("safari")
        || name.contains("firefox")
    {
        WorkloadClass::Browsing
    } else if name.contains("music") || name.contains("vlc") || name.contains("quicktime") {
        WorkloadClass::Media
    } else {
        WorkloadClass::Other
    }
}

/// The old host fact's publication clock is not the original sensor clock.
/// Require a separately sampled monotonic-age witness for THIS tick, with
/// bounded 500ms skew (the existing pressure sensor's polling interval).
/// The scheduler's 10-second "Fresh" flag is nowhere near sufficient.
fn joint_pressure_age_acceptable(
    measured: Option<(u64, std::time::Duration)>,
    now_ns: u64,
) -> bool {
    now_ns > 0
        && measured.is_some_and(|(stamp, age)| stamp == now_ns && age <= JOINT_PRESSURE_MAX_AGE)
}

#[cfg(test)]
mod tests {
    use super::*;
    use apollo_engine::engine::capability_graph::{CapabilityId, CapabilityNode, CapacityUnit};
    use apollo_engine::engine::cognitive_runtime::{
        CognitiveRequest, CognitiveRollout, CognitiveRuntime,
    };
    use apollo_engine::engine::machine_understanding::UnderstandingQuery;
    use apollo_engine::engine::rsi::GenerationId;
    use apollo_engine::engine::unified_cognitive_state::{UnifiedState, UnifiedStateInputs};
    use apollo_engine::engine::world_state::{FeatureStore, WorldIdentity};

    #[test]
    fn host_cpu_fact_uses_original_mach_stamp_once_and_remains_direct() {
        let world = world();
        let mut daemon = MachineUnderstandingDaemon::new(&world, 77, None);
        let t = 200_000_000_000_u64;
        daemon.last_console_ns = t;
        daemon.last_display_ns = t;
        daemon.last_research_ns = t;
        daemon.last_persist_ns = t;
        daemon.last_launchd_request_ns = t;
        let producer_sample = Instant::now();
        daemon.set_host_cpu_busy(t, t - 200_000_000, producer_sample, 0.61);
        let first = daemon.tick(
            &world,
            &System::new(),
            false,
            &capabilities(),
            None,
            None,
            WorkloadClass::Idle,
            false,
            t,
        );
        let claim = first
            .answer_at(UnderstandingQuery::Inventory, t)
            .answer
            .claims
            .into_iter()
            .find(|claim| claim.descriptor == Some(DESC_HOST_CPU_BUSY))
            .expect("host cpu direct observation");
        assert_eq!(claim.source, Some(HOST_SOURCE));
        assert_eq!(claim.observed_ns, t - 200_000_000);
        assert_eq!(claim.quality, ObservationQuality::Direct);
        assert_eq!(claim.value, Some(FactValue::Scalar { value: 0.61 }));
        let first_sequence = daemon.host_sequence;
        // Offering the identical cached acquisition a second time is not a
        // second learning label, despite the daemon ticking again.
        // Even a slightly different reconstructed stamp must not turn the
        // identical producer Instant into another observation.
        daemon.set_host_cpu_busy(t + 1_000_000_000, t - 150_000_000, producer_sample, 0.61);
        let second = daemon.tick(
            &world,
            &System::new(),
            false,
            &capabilities(),
            None,
            None,
            WorkloadClass::Idle,
            false,
            t + 1_000_000_000,
        );
        assert_eq!(daemon.host_sequence, first_sequence);
        assert!(second
            .answer_at(UnderstandingQuery::Inventory, t + 1_000_000_000)
            .answer
            .claims
            .iter()
            .any(|item| item.descriptor == Some(DESC_HOST_CPU_BUSY)
                && item.observed_ns == t - 200_000_000));
        daemon.set_host_cpu_busy(
            t + 2_000_000_000,
            t + 1_000_000_000,
            producer_sample + std::time::Duration::from_secs(1),
            f64::NAN,
        );
        daemon.tick(
            &world,
            &System::new(),
            false,
            &capabilities(),
            None,
            None,
            WorkloadClass::Idle,
            false,
            t + 2_000_000_000,
        );
        assert_eq!(daemon.host_sequence, first_sequence);
        daemon.set_host_cpu_busy(
            t + 3_000_000_000,
            t + 2_800_000_000,
            producer_sample + std::time::Duration::from_secs(2),
            0.71,
        );
        daemon.tick(
            &world,
            &System::new(),
            false,
            &capabilities(),
            None,
            None,
            WorkloadClass::Idle,
            false,
            t + 3_000_000_000,
        );
        assert_eq!(daemon.host_sequence, first_sequence + 1);
    }

    #[test]
    fn mach_cpu_polled_after_world_clock_pair_keeps_original_stamp_and_later_real_issue() {
        let world = world();
        let mut daemon = MachineUnderstandingDaemon::new(&world, 77, None);
        let tick = 200_000_000_000_u64;
        daemon.last_console_ns = tick;
        daemon.last_display_ns = tick;
        daemon.last_research_ns = tick;
        daemon.last_persist_ns = tick;
        daemon.last_launchd_request_ns = tick;
        let mach_at = Instant::now();
        // The independent sensor finished 20ms AFTER the already paired
        // world timestamp; an actual owner receipt 60ms after world time
        // still proves the physical acquisition before prospective issuance.
        let acquired_ns = tick + 20_000_000;
        let receipt_ns = tick + 60_000_000;
        daemon.set_host_cpu_busy_with_receipt(tick, receipt_ns, acquired_ns, mach_at, 0.46);
        let snapshot = daemon.tick_with_physical_times(
            &world,
            &System::new(),
            false,
            None,
            &capabilities(),
            None,
            None,
            WorkloadClass::Idle,
            false,
            tick,
            || Some(tick + 70_000_000),
        );
        let fact = snapshot
            .answer_at(UnderstandingQuery::Inventory, tick + 70_000_000)
            .answer
            .claims
            .into_iter()
            .find(|claim| claim.descriptor == Some(DESC_HOST_CPU_BUSY))
            .expect("new Mach CPU sample after world pair must be retained");
        assert_eq!(fact.observed_ns, acquired_ns);
        assert_eq!(fact.source, Some(HOST_SOURCE));
        assert_eq!(fact.quality, ObservationQuality::Direct);
        assert_eq!(fact.value, Some(FactValue::Scalar { value: 0.46 }));
        let original_sequence = daemon.host_sequence;
        daemon.set_host_cpu_busy_with_receipt(
            tick + 1_000_000_000,
            tick + 1_060_000_000,
            tick + 1_020_000_000,
            mach_at,
            0.46,
        );
        daemon.tick_with_physical_times(
            &world,
            &System::new(),
            false,
            None,
            &capabilities(),
            None,
            None,
            WorkloadClass::Idle,
            false,
            tick + 1_000_000_000,
            || Some(tick + 1_070_000_000),
        );
        assert_eq!(
            daemon.host_sequence, original_sequence,
            "Mach Instant replay"
        );

        daemon.set_host_cpu_busy_with_receipt(
            tick + 2_000_000_000,
            tick + 2_050_000_000,
            tick + 2_050_000_001,
            mach_at + std::time::Duration::from_secs(2),
            0.51,
        );
        assert!(
            daemon.host_cpu_for_tick.is_none(),
            "future relative to independent receipt"
        );
        daemon.set_host_cpu_busy_with_receipt(
            tick + 2_000_000_000,
            tick + 2_050_000_000,
            tick - 1_000_000_001,
            mach_at + std::time::Duration::from_secs(2),
            0.51,
        );
        assert!(
            daemon.host_cpu_for_tick.is_none(),
            "stale 3-second physical window"
        );
    }

    #[test]
    fn pressure_cache_replay_never_mints_new_source6_labels_or_fabricates_forecast_outcomes() {
        let world = world();
        let mut daemon = MachineUnderstandingDaemon::new(&world, 77, None);
        let t = 200_000_000_000_u64;
        daemon.last_console_ns = t;
        daemon.last_display_ns = t;
        daemon.last_research_ns = t;
        daemon.last_persist_ns = t;
        daemon.last_launchd_request_ns = t;
        let acquired = Instant::now();
        daemon.set_host_pressure_sample(t, t - 100_000_000, acquired, 1, 0.2);
        let first = daemon.tick(
            &world,
            &System::new(),
            false,
            &capabilities(),
            Some(0.2),
            Some(30.0),
            WorkloadClass::Idle,
            true,
            t,
        );
        let pressure_claim = first
            .answer_at(UnderstandingQuery::Inventory, t)
            .answer
            .claims
            .into_iter()
            .find(|claim| claim.descriptor == Some(DESC_PRESSURE))
            .expect("first genuine acquisition");
        assert_eq!(pressure_claim.quality, ObservationQuality::Direct);
        assert_eq!(pressure_claim.observed_ns, t - 100_000_000);
        let first_sequence = daemon.host_sequence;
        for (cycle, reconstructed_stamp) in [
            (t + 500_000_000, t + 200_000_000),
            (t + 1_000_000_000, t + 300_000_000),
        ] {
            // The paired stamp shifts even though the exact acquisition
            // Instant and generation are the same. It is still a replay.
            daemon.set_host_pressure_sample(cycle, reconstructed_stamp, acquired, 1, 0.2);
            let snapshot = daemon.tick(
                &world,
                &System::new(),
                false,
                &capabilities(),
                Some(0.2),
                Some(30.0),
                WorkloadClass::Idle,
                true,
                cycle,
            );
            assert!(snapshot
                .answer_at(UnderstandingQuery::Inventory, cycle)
                .answer
                .claims
                .iter()
                .any(|claim| claim.descriptor == Some(DESC_PRESSURE)
                    && claim.observed_ns == t - 100_000_000));
            assert_eq!(
                snapshot
                    .forecast_scores
                    .iter()
                    .find(|score| score.descriptor == DESC_PRESSURE)
                    .map_or(0, |score| score.resolved),
                0,
                "a cached physical sample cannot score its own future"
            );
        }
        assert_eq!(daemon.host_sequence, first_sequence);

        // A later genuine new VM generation creates one new Source6 claim.
        let new_tick = t + 2_000_000_000;
        daemon.set_host_pressure_sample(
            new_tick,
            new_tick - 150_000_000,
            acquired + std::time::Duration::from_secs(2),
            2,
            0.4,
        );
        let fresh = daemon.tick(
            &world,
            &System::new(),
            false,
            &capabilities(),
            Some(0.4),
            Some(30.0),
            WorkloadClass::Idle,
            true,
            new_tick,
        );
        assert_eq!(daemon.host_sequence, first_sequence + 1);
        assert!(fresh
            .answer_at(UnderstandingQuery::Inventory, new_tick)
            .answer
            .claims
            .iter()
            .any(|claim| claim.descriptor == Some(DESC_PRESSURE)
                && claim.observed_ns == new_tick - 150_000_000
                && claim.value == Some(FactValue::Scalar { value: 0.4 })));
    }

    #[test]
    fn physical_pressure_forecasts_use_actual_late_issue_not_tick_start() {
        let world = world();
        let mut daemon = MachineUnderstandingDaemon::new(&world, 77, None);
        let t = 200_000_000_000_u64;
        daemon.last_console_ns = t;
        daemon.last_display_ns = t;
        daemon.last_launchd_request_ns = t;
        let acquired = Instant::now();
        let mut predicted = 0;
        for step in 0..12_u64 {
            let tick = t + step * 2_000_000_000;
            // The VM acquisition predates the owner tick by 200ms; actual
            // ingestion/forecast issue is 450ms AFTER the tick started.
            daemon.set_host_pressure_sample(
                tick,
                tick - 200_000_000,
                acquired + std::time::Duration::from_secs(step * 2),
                step + 1,
                0.2 + step as f64 * 0.01,
            );
            let snapshot = daemon.tick_with_physical_times(
                &world,
                &System::new(),
                false,
                None,
                &capabilities(),
                Some(0.2 + step as f64 * 0.01),
                Some(30.0),
                WorkloadClass::Idle,
                true,
                tick,
                || Some(tick + 450_000_000),
            );
            for forecast in snapshot
                .forecasts
                .iter()
                .filter(|f| f.source == HOST_SOURCE && f.descriptor == DESC_PRESSURE)
            {
                predicted += 1;
                assert_eq!(forecast.issued_ns, tick + 450_000_000);
                assert!(forecast.target_at_ns > forecast.issued_ns);
                assert!(forecast.issued_ns > tick - 200_000_000);
            }
        }
        assert!(
            predicted > 0,
            "enough fresh genuine generations should issue predictions"
        );
    }

    #[test]
    fn direct_mach_cpu_late_issue_has_physical_prospective_target_and_censored_bad_clock() {
        let world = world();
        let mut daemon = MachineUnderstandingDaemon::new(&world, 77, None);
        let t = 200_000_000_000_u64;
        daemon.last_console_ns = t;
        daemon.last_display_ns = t;
        daemon.last_launchd_request_ns = t;
        let sample_instant = Instant::now();
        // An unavailable clock may not turn an earlier Mach acquisition into
        // a presumed forecast issued at the beginning of this owner cycle.
        daemon.set_host_cpu_busy(t, t - 200_000_000, sample_instant, 0.31);
        let refused = daemon.tick_with_physical_times(
            &world,
            &System::new(),
            false,
            None,
            &capabilities(),
            None,
            Some(30.0),
            WorkloadClass::Idle,
            true,
            t,
            || None,
        );
        assert!(!refused
            .answer_at(UnderstandingQuery::Inventory, t)
            .answer
            .claims
            .iter()
            .any(|claim| claim.descriptor == Some(DESC_HOST_CPU_BUSY)));

        let mut forecasts = 0;
        let mut resolved = 0;
        for step in 0..12_u64 {
            let tick = t + step * 2_000_000_000;
            let sample_ns = tick - 200_000_000;
            daemon.set_host_cpu_busy(
                tick,
                sample_ns,
                sample_instant + std::time::Duration::from_secs(step * 2),
                0.31 + step as f64 * 0.01,
            );
            let issued = tick + 450_000_000;
            let snapshot = daemon.tick_with_physical_times(
                &world,
                &System::new(),
                false,
                None,
                &capabilities(),
                None,
                Some(30.0),
                WorkloadClass::Idle,
                true,
                tick,
                || Some(issued),
            );
            for prediction in snapshot
                .forecasts
                .iter()
                .filter(|f| f.source == HOST_SOURCE && f.descriptor == DESC_HOST_CPU_BUSY)
            {
                forecasts += 1;
                assert_eq!(prediction.issued_ns, issued);
                assert!(prediction.target_at_ns > issued);
                assert!(prediction.expires_ns <= sample_ns + FACT_TTL_NS);
            }
            resolved = snapshot
                .forecast_scores
                .iter()
                .find(|f| f.descriptor == DESC_HOST_CPU_BUSY)
                .map_or(0, |f| f.resolved);
        }
        assert!(
            forecasts > 0,
            "genuine CPU Direct must reach prospective Forecast"
        );
        assert!(
            resolved > 0,
            "a later physical CPU sample should resolve an issued forecast"
        );
    }

    #[test]
    fn process_census_age_is_physical_not_later_owner_publication() {
        let world = world();
        let mut daemon = MachineUnderstandingDaemon::new(&world, 77, None);
        let physical = 200_000_000_000_u64;
        let owner = physical + 2_000_000_000;
        let _ = daemon.tick_with_physical_times(
            &world,
            &System::new(),
            true,
            Some(physical),
            &capabilities(),
            None,
            Some(30.0),
            WorkloadClass::Idle,
            false,
            owner,
            || Some(owner),
        );
        assert_eq!(daemon.last_real_process_census_ns, Some(physical));
        let _ = daemon.tick_with_physical_times(
            &world,
            &System::new(),
            false,
            None,
            &capabilities(),
            None,
            Some(30.0),
            WorkloadClass::Idle,
            false,
            owner + 2_000_000_000,
            || None,
        );
        assert_eq!(daemon.last_real_process_census_ns, Some(physical));
        assert!(daemon
            .runtime
            .snapshot()
            .source_census
            .contains_key(&PROCESS_SOURCE));
        let expired = daemon.tick_with_physical_times(
            &world,
            &System::new(),
            false,
            None,
            &capabilities(),
            None,
            Some(30.0),
            WorkloadClass::Idle,
            false,
            physical + 5_000_000_001,
            || None,
        );
        assert!(
            !expired.source_census.contains_key(&PROCESS_SOURCE),
            "physical 5-second lifetime must not be shifted by late owner publication"
        );
    }

    #[test]
    fn real_completed_cycle_receipt_is_direct_once_and_never_borrows_rolling_p95() {
        let world = world();
        let mut daemon = MachineUnderstandingDaemon::new(&world, 77, None);
        let system = System::new();
        let caps = capabilities();
        let t = 100_000_000_000;
        daemon.set_completed_cycle_sample(
            world.identity,
            7,
            t - 40_000_000,
            std::time::Duration::from_millis(42),
        );
        let first = daemon.tick(
            &world,
            &system,
            false,
            &caps,
            None,
            Some(30.0),
            WorkloadClass::Idle,
            true,
            t,
        );
        let direct = first
            .answer_at(UnderstandingQuery::Inventory, t)
            .answer
            .claims
            .into_iter()
            .find(|claim| claim.descriptor == Some(DESC_APOLLO_CYCLE_ELAPSED))
            .expect("genuine completed cycle");
        assert_eq!(direct.quality, ObservationQuality::Direct);
        assert_eq!(direct.observed_ns, t - 40_000_000);
        assert_eq!(
            first.projection.slots[7].unwrap().quality,
            ObservationQuality::Derived
        );
        let first_sequence = daemon.host_sequence;
        let repeated = daemon.tick(
            &world,
            &system,
            false,
            &caps,
            None,
            Some(30.0),
            WorkloadClass::Idle,
            true,
            t + 500_000_000,
        );
        assert_eq!(daemon.host_sequence, first_sequence);
        assert!(repeated
            .answer_at(UnderstandingQuery::Inventory, t + 500_000_000)
            .answer
            .claims
            .iter()
            .any(|claim| claim.descriptor == Some(DESC_APOLLO_CYCLE_ELAPSED)
                && claim.observed_ns == t - 40_000_000));
        daemon.set_completed_cycle_sample(
            world.identity,
            7,
            t + 600_000_000,
            std::time::Duration::from_millis(40),
        );
        let _ = daemon.tick(
            &world,
            &system,
            false,
            &caps,
            None,
            Some(30.0),
            WorkloadClass::Idle,
            true,
            t + 1_000_000_000,
        );
        assert_eq!(daemon.host_sequence, first_sequence);
        daemon.set_completed_cycle_sample(
            world.identity,
            8,
            t + 1_500_000_000,
            std::time::Duration::from_millis(48),
        );
        let future = daemon.tick(
            &world,
            &system,
            false,
            &caps,
            None,
            Some(30.0),
            WorkloadClass::Idle,
            true,
            t + 2_000_000_000,
        );
        assert_eq!(daemon.host_sequence, first_sequence + 1);
        assert!(future
            .answer_at(UnderstandingQuery::Inventory, t + 2_000_000_000)
            .answer
            .claims
            .iter()
            .any(|claim| claim.descriptor == Some(DESC_APOLLO_CYCLE_ELAPSED)
                && claim.observed_ns == t + 1_500_000_000));
    }

    #[test]
    fn invalid_pressure_acquisition_never_mints_direct_source6() {
        let world = world();
        let mut daemon = MachineUnderstandingDaemon::new(&world, 77, None);
        let t = 200_000_000_000_u64;
        daemon.last_console_ns = t;
        daemon.last_display_ns = t;
        daemon.last_launchd_request_ns = t;
        let acquired = Instant::now();
        for (index, (generation, age_ns, pressure)) in [
            (0, -100_000_000_i64, 0.3),
            (1, -2_100_000_000, 0.3),
            (2, 1, 0.3),
            (3, -100_000_000, f64::NAN),
            (4, -100_000_000, 1.2),
        ]
        .into_iter()
        .enumerate()
        {
            let at = t + index as u64 * 100_000_000;
            let stamp = at.checked_add_signed(age_ns).unwrap();
            daemon.set_host_pressure_sample(at, stamp, acquired, generation, pressure);
            let snapshot = daemon.tick(
                &world,
                &System::new(),
                false,
                &capabilities(),
                None,
                Some(30.0),
                WorkloadClass::Idle,
                false,
                at,
            );
            assert!(!snapshot
                .answer_at(UnderstandingQuery::Inventory, at)
                .answer
                .claims
                .iter()
                .any(|claim| claim.descriptor == Some(DESC_PRESSURE)
                    && claim.quality == ObservationQuality::Direct));
        }
    }

    #[test]
    fn r97_background_pressure_cache_is_not_fake_simultaneous_direct_pair() {
        let tick = 200_000_000_000;
        assert!(!joint_pressure_age_acceptable(None, tick));
        assert!(!joint_pressure_age_acceptable(
            Some((tick, std::time::Duration::from_secs(8))),
            tick
        ));
        assert!(!joint_pressure_age_acceptable(
            Some((tick - 1, std::time::Duration::from_millis(1))),
            tick
        ));
        assert!(!joint_pressure_age_acceptable(
            Some((tick, std::time::Duration::from_millis(501))),
            tick
        ));
        assert!(joint_pressure_age_acceptable(
            Some((tick, std::time::Duration::from_millis(500))),
            tick
        ));
        assert!(!joint_pressure_age_acceptable(
            Some((tick, std::time::Duration::ZERO)),
            0
        ));
    }

    fn world() -> WorldStateSnapshot {
        WorldStateSnapshot::new(
            WorldIdentity {
                daemon_epoch: 1122,
                revision: 1,
                capability_revision: 7,
                thermal_revision: 1,
                process_revision: 1,
                session_revision: 1,
                ..WorldIdentity::default()
            },
            1,
            FeatureStore::try_new(1, Vec::new()).unwrap(),
        )
        .unwrap()
    }

    fn capabilities() -> CapabilityGraph {
        CapabilityGraph::try_new(
            7,
            "macos-real-test",
            vec![CapabilityNode::capacity(
                CapabilityId::CpuInteractive,
                CapabilityState::Verified,
                Some(4),
                CapacityUnit::Workers,
            )],
        )
        .unwrap()
    }

    #[test]
    fn joint_sampling_clock_resolves_without_a_second_census() {
        let world = world();
        let mut daemon = MachineUnderstandingDaemon::new(&world, 77, None);
        let mut identity = understanding_identity(&world);
        let pid = 17;
        let entity = process_instance_id_precise(identity.world.daemon_epoch, pid, 123, 0).unwrap();
        let first = 200_000_000_000;
        let scope = ProcessSamplingScope {
            source_generation: daemon.process_generation,
            workload_id: identity.world.workload_id,
            context_revision: identity.context_revision,
            workload: WorkloadClass::Browsing,
        };
        daemon
            .process_sampler
            .choose(1, 0, 1, first, scope, |_| pid);
        daemon.process_sampler.verified_identity(pid, entity, first);

        for step in 0..=16 {
            let now = first + step * 2_400_000_000;
            identity.world.revision = step + 1;
            assert!(daemon.runtime.begin_cycle(UnderstandingCycleInput {
                identity,
                now_host_ns: now,
                workload: scope.workload,
                cycle_p95_ms: None,
                optional_work_allowed: true,
            }));
            let host = daemon.fact(
                HOST_SOURCE,
                DESC_PRESSURE,
                EntityId(1),
                EntityKind::Host,
                FactValue::Scalar { value: 0.3 },
                ObservationQuality::Direct,
                now,
                identity,
            );
            daemon.runtime.ingest(&daemon.host_permit, host, now);
            if step == 0 {
                let rss = daemon.fact(
                    PROCESS_SOURCE,
                    DESC_PROCESS_MEMORY,
                    entity,
                    EntityKind::ProcessInstance,
                    FactValue::Count { value: 1024 },
                    ObservationQuality::Direct,
                    now,
                    identity,
                );
                daemon.runtime.ingest(&daemon.process_permit, rss, now);
                assert!(daemon.runtime.observe_joint_resources(entity, now));
                let window = daemon.runtime.pending_joint_sample().unwrap();
                let earliest = window.earliest_ns();
                let before_earliest = earliest - 900_000_000;
                assert_eq!(
                    daemon.joint_sample_wait(before_earliest).unwrap(),
                    std::time::Duration::from_millis(900),
                    "wake for Source6 at the lower frozen boundary, not the target midpoint"
                );
                assert!(window.contains(earliest));
                assert!(window.contains(earliest + 450_000_000));
                assert_eq!(
                    std::time::Duration::from_nanos(450_000_000),
                    JOINT_PRESSURE_MAX_AGE - std::time::Duration::from_millis(50),
                    "a 450ms pre-RSS owner stage is admissible only with early Source6 acquisition"
                );
                assert!(!window.contains(window.target_ns() + 450_000_000));
                let near_end = window.target_ns() + 350_000_000;
                assert!(
                    daemon.joint_sample_wait(near_end).unwrap()
                        <= std::time::Duration::from_millis(50),
                    "a prospective final 50ms must not oversleep by 100ms"
                );
                assert!(daemon
                    .joint_sample_wait(window.target_ns() + 401_000_000)
                    .is_none());
            } else {
                assert!(!daemon.observe_reserved_joint_sample_with_clock(
                    identity,
                    now,
                    Instant::now(),
                    JOINT_PRESSURE_MAX_AGE + std::time::Duration::from_millis(1),
                    |_| panic!("stale pressure must not probe a PID"),
                    || panic!("stale pressure must not acquire clock"),
                ));
                if step == 1 {
                    // The earlier stages of the owner tick can take 25ms.
                    // A subsequently fast native read is still a valid
                    // physical acquisition; old code wrongly used 25ms as
                    // RSS syscall latency and censored this window.
                    assert!(!daemon.observe_reserved_joint_sample_with_clock(
                        identity,
                        now,
                        Instant::now(),
                        std::time::Duration::ZERO,
                        |_| {
                            std::thread::sleep(std::time::Duration::from_millis(6));
                            Some((123, 0, 1025))
                        },
                        || Some(now + 1_000),
                    ));
                }
                assert!(daemon.observe_reserved_joint_sample_with_clock(
                    identity,
                    now,
                    if step == 1 {
                        Instant::now() - std::time::Duration::from_millis(25)
                    } else {
                        Instant::now()
                    },
                    std::time::Duration::ZERO,
                    |requested| {
                        assert_eq!(requested, pid);
                        Some((123, 0, 1024 + step))
                    },
                    || Some(now + 1_000),
                ));
            }
        }
        let result = daemon.runtime.publish_cycle(first + 16 * 2_400_000_000);
        assert_eq!(result.joint_resource_evidence.training_resolved, 8);
        assert_eq!(result.joint_resource_evidence.heldout_scored, 8);
        assert_eq!(result.joint_resource_evidence.historical_completed, 1);
        assert!(!result.joint_resource_evidence.causal_proof);
        assert_eq!(daemon.process_sampler.stats().refreshed_censuses, 1);
        assert!(daemon
            .joint_sample_wait(first + 16 * 2_400_000_000)
            .is_none());
    }

    #[test]
    fn early_joint_wakeup_admits_only_real_physical_acquisitions_after_450ms_owner_work() {
        let world = world();
        let mut daemon = MachineUnderstandingDaemon::new(&world, 77, None);
        let mut identity = understanding_identity(&world);
        let pid = 17;
        let entity = process_instance_id_precise(identity.world.daemon_epoch, pid, 123, 0).unwrap();
        let first = 200_000_000_000_u64;
        let scope = ProcessSamplingScope {
            source_generation: daemon.process_generation,
            workload_id: identity.world.workload_id,
            context_revision: identity.context_revision,
            workload: WorkloadClass::Browsing,
        };
        daemon
            .process_sampler
            .choose(1, 0, 1, first, scope, |_| pid);
        daemon.process_sampler.verified_identity(pid, entity, first);
        assert!(daemon.runtime.begin_cycle(UnderstandingCycleInput {
            identity,
            now_host_ns: first,
            workload: scope.workload,
            cycle_p95_ms: None,
            optional_work_allowed: true,
        }));
        for (source, descriptor, kind, value) in [
            (
                HOST_SOURCE,
                DESC_PRESSURE,
                EntityKind::Host,
                FactValue::Scalar { value: 0.3 },
            ),
            (
                PROCESS_SOURCE,
                DESC_PROCESS_MEMORY,
                EntityKind::ProcessInstance,
                FactValue::Count { value: 1024 },
            ),
        ] {
            let fact = daemon.fact(
                source,
                descriptor,
                if source == HOST_SOURCE {
                    EntityId(1)
                } else {
                    entity
                },
                kind,
                value,
                ObservationQuality::Direct,
                first,
                identity,
            );
            let permit = if source == HOST_SOURCE {
                &daemon.host_permit
            } else {
                &daemon.process_permit
            };
            assert!(matches!(
                daemon.runtime.ingest(permit, fact, first),
                IngestDisposition::Inserted | IngestDisposition::Updated
            ));
        }
        assert!(daemon.runtime.observe_joint_resources(entity, first));
        let slot = daemon.runtime.pending_joint_sample().unwrap();
        let wake = slot.earliest_ns();
        assert_eq!(
            daemon.joint_sample_wait(wake - 100_000_000),
            Some(std::time::Duration::from_millis(100))
        );
        let physical_rss = wake + 450_000_000;
        assert!(slot.contains(wake) && slot.contains(physical_rss));
        identity.world.revision += 1;
        assert!(daemon.runtime.begin_cycle(UnderstandingCycleInput {
            identity,
            now_host_ns: wake,
            workload: scope.workload,
            cycle_p95_ms: None,
            optional_work_allowed: true,
        }));
        let pressure = daemon.fact(
            HOST_SOURCE,
            DESC_PRESSURE,
            EntityId(1),
            EntityKind::Host,
            FactValue::Scalar { value: 0.35 },
            ObservationQuality::Direct,
            wake,
            identity,
        );
        assert!(matches!(
            daemon.runtime.ingest(&daemon.host_permit, pressure, wake),
            IngestDisposition::Inserted | IngestDisposition::Updated
        ));
        assert!(daemon.observe_reserved_joint_sample_with_clock(
            identity,
            wake,
            Instant::now() - std::time::Duration::from_millis(450),
            std::time::Duration::ZERO,
            |requested| {
                assert_eq!(requested, pid);
                Some((123, 0, 2048))
            },
            || Some(physical_rss),
        ));
        assert_eq!(
            daemon.runtime.pending_joint_sample().unwrap().target_ns(),
            physical_rss + 2_400_000_000
        );

        // The old midpoint wake plus exactly the same owner-work latency is
        // physically OUTSIDE the frozen window. It cannot be backdated.
        assert!(!slot.contains(slot.target_ns() + 450_000_000));
        assert_eq!(slot.earliest_ns(), slot.target_ns() - 400_000_000);
    }

    #[test]
    fn preissued_joint_consumes_first_native_census_anchor_before_fair_probe_delay() {
        let world = world();
        let mut daemon = MachineUnderstandingDaemon::new(&world, 77, None);
        let mut identity = understanding_identity(&world);
        let first = 200_000_000_000_u64;
        let pid = 17_u32;
        let entity = process_instance_id_precise(identity.world.daemon_epoch, pid, 123, 0).unwrap();
        let pids = [17_u32, 20, 21, 22, 23, 24];
        let scope = ProcessSamplingScope {
            source_generation: daemon.process_generation,
            workload_id: identity.world.workload_id,
            context_revision: identity.context_revision,
            workload: WorkloadClass::Browsing,
        };
        assert!(daemon.runtime.begin_cycle(UnderstandingCycleInput {
            identity,
            now_host_ns: first,
            workload: scope.workload,
            cycle_p95_ms: None,
            optional_work_allowed: true,
        }));
        let (selected, _) = daemon
            .process_sampler
            .choose(6, 0, 6, first, scope, |i| pids[i]);
        assert_eq!(selected.len(), 6);
        daemon.process_sampler.verified_identity(pid, entity, first);
        for (source, descriptor, kind, value, target) in [
            (
                HOST_SOURCE,
                DESC_PRESSURE,
                EntityKind::Host,
                FactValue::Scalar { value: 0.3 },
                EntityId(1),
            ),
            (
                PROCESS_SOURCE,
                DESC_PROCESS_MEMORY,
                EntityKind::ProcessInstance,
                FactValue::Count { value: 1_024 },
                entity,
            ),
        ] {
            let fact = daemon.fact(
                source,
                descriptor,
                target,
                kind,
                value,
                ObservationQuality::Direct,
                first,
                identity,
            );
            let permit = if source == HOST_SOURCE {
                &daemon.host_permit
            } else {
                &daemon.process_permit
            };
            assert!(matches!(
                daemon.runtime.ingest(permit, fact, first),
                IngestDisposition::Inserted | IngestDisposition::Updated
            ));
        }
        assert!(daemon.runtime.observe_joint_resources(entity, first));
        let slot = daemon.runtime.pending_joint_sample().unwrap();
        let owner_ns = slot.target_ns() + 100_000_000;
        let pressure_ns = slot.target_ns() - 380_000_000;
        let native_rss_ns = owner_ns + 2_000_000;
        assert!(slot.contains(pressure_ns) && slot.contains(native_rss_ns));
        identity.world.revision += 1;
        assert!(daemon.runtime.begin_cycle(UnderstandingCycleInput {
            identity,
            now_host_ns: owner_ns,
            workload: scope.workload,
            cycle_p95_ms: None,
            optional_work_allowed: true,
        }));
        let (selected, _) = daemon
            .process_sampler
            .choose(6, 0, 6, owner_ns, scope, |i| pids[i]);
        assert_eq!(selected.len(), 6);
        assert_eq!(
            selected[0], 0,
            "the pinned native PID is sampled before fair slots"
        );
        daemon
            .process_sampler
            .verified_identity(pid, entity, owner_ns);
        let pressure = daemon.fact(
            HOST_SOURCE,
            DESC_PRESSURE,
            EntityId(1),
            EntityKind::Host,
            FactValue::Scalar { value: 0.35 },
            ObservationQuality::Direct,
            pressure_ns,
            identity,
        );
        assert!(matches!(
            daemon
                .runtime
                .ingest(&daemon.host_permit, pressure, owner_ns),
            IngestDisposition::Inserted | IngestDisposition::Updated
        ));
        let rss = daemon.fact(
            PROCESS_SOURCE,
            DESC_PROCESS_MEMORY,
            entity,
            EntityKind::ProcessInstance,
            FactValue::Count { value: 2_048 },
            ObservationQuality::Direct,
            native_rss_ns,
            identity,
        );
        assert!(matches!(
            daemon
                .runtime
                .ingest(&daemon.process_permit, rss, native_rss_ns),
            IngestDisposition::Inserted | IngestDisposition::Updated
        ));

        assert!(
            !daemon.consume_preissued_joint_from_census(EntityId(2), owner_ns, native_rss_ns),
            "wrong physical process is never the reserved anchor"
        );
        assert!(
            daemon.consume_preissued_joint_from_census(entity, owner_ns, native_rss_ns),
            "the FIRST authenticated native RSS must satisfy the preissued window"
        );
        assert!(
            !daemon.consume_preissued_joint_from_census(entity, owner_ns, native_rss_ns),
            "same physical pair must not score a second time"
        );
        assert_eq!(
            daemon
                .runtime
                .publish_cycle(owner_ns)
                .joint_resource_evidence
                .training_resolved,
            1
        );
        assert_eq!(
            daemon.reserved_joint_probe_pressure_age(owner_ns, true),
            None,
            "no second PID syscall after the first genuine census acquisition scored"
        );
    }

    #[test]
    fn reserved_joint_retries_native_rss_against_original_direct_vm_without_new_generation() {
        let world = world();
        let mut daemon = MachineUnderstandingDaemon::new(&world, 77, None);
        let mut identity = understanding_identity(&world);
        let pid = 17;
        let entity = process_instance_id_precise(identity.world.daemon_epoch, pid, 123, 0).unwrap();
        let first = 200_000_000_000_u64;
        let scope = ProcessSamplingScope {
            source_generation: daemon.process_generation,
            workload_id: identity.world.workload_id,
            context_revision: identity.context_revision,
            workload: WorkloadClass::Browsing,
        };
        daemon
            .process_sampler
            .choose(1, 0, 1, first, scope, |_| pid);
        daemon.process_sampler.verified_identity(pid, entity, first);
        assert!(daemon.runtime.begin_cycle(UnderstandingCycleInput {
            identity,
            now_host_ns: first,
            workload: scope.workload,
            cycle_p95_ms: None,
            optional_work_allowed: true,
        }));
        let initial_pressure = daemon.fact(
            HOST_SOURCE,
            DESC_PRESSURE,
            EntityId(1),
            EntityKind::Host,
            FactValue::Scalar { value: 0.3 },
            ObservationQuality::Direct,
            first,
            identity,
        );
        let initial_rss = daemon.fact(
            PROCESS_SOURCE,
            DESC_PROCESS_MEMORY,
            entity,
            EntityKind::ProcessInstance,
            FactValue::Count { value: 1_024 },
            ObservationQuality::Direct,
            first,
            identity,
        );
        assert!(matches!(
            daemon
                .runtime
                .ingest(&daemon.host_permit, initial_pressure, first),
            IngestDisposition::Inserted | IngestDisposition::Updated,
        ));
        assert!(matches!(
            daemon
                .runtime
                .ingest(&daemon.process_permit, initial_rss, first),
            IngestDisposition::Inserted | IngestDisposition::Updated,
        ));
        assert!(daemon.runtime.observe_joint_resources(entity, first));
        let slot = daemon.runtime.pending_joint_sample().unwrap();
        let acquired_vm = slot.earliest_ns();
        identity.world.revision += 1;
        assert!(daemon.runtime.begin_cycle(UnderstandingCycleInput {
            identity,
            now_host_ns: acquired_vm,
            workload: scope.workload,
            cycle_p95_ms: None,
            optional_work_allowed: true,
        }));
        let pressure = daemon.fact(
            HOST_SOURCE,
            DESC_PRESSURE,
            EntityId(1),
            EntityKind::Host,
            FactValue::Scalar { value: 0.36 },
            ObservationQuality::Direct,
            acquired_vm,
            identity,
        );
        assert!(matches!(
            daemon
                .runtime
                .ingest(&daemon.host_permit, pressure, acquired_vm),
            IngestDisposition::Inserted | IngestDisposition::Updated
        ));
        assert_eq!(
            daemon.reserved_joint_probe_pressure_age(acquired_vm, true),
            Some(std::time::Duration::ZERO)
        );
        assert!(!daemon.observe_reserved_joint_sample_with_clock(
            identity,
            acquired_vm,
            Instant::now(),
            std::time::Duration::ZERO,
            |_| None,
            || Some(acquired_vm),
        ));
        assert_eq!(
            daemon.runtime.pending_joint_sample().unwrap().target_ns(),
            slot.target_ns()
        );
        assert_eq!(
            daemon
                .runtime
                .publish_cycle(acquired_vm)
                .joint_resource_evidence
                .training_resolved,
            0
        );

        // The VM reader has NOT acquired a new sample or sequence. Its
        // original timestamp is still within the frozen window and <=500ms
        // before the next physical RSS. The old gate rejected this retry.
        let retry_ns = acquired_vm + 100_000_000;
        identity.world.revision += 1;
        assert!(daemon.runtime.begin_cycle(UnderstandingCycleInput {
            identity,
            now_host_ns: retry_ns,
            workload: scope.workload,
            cycle_p95_ms: None,
            optional_work_allowed: true,
        }));
        daemon.pressure_new_this_tick = false;
        // A swap-only cache turnover supplies no current VM scalar, but the
        // previously acquired Direct Source6 fact still carries its ORIGINAL
        // physical timestamp and generation. Retry may use only that fact.
        let absent_vm_cache: Option<f64> = None;
        assert!(absent_vm_cache.is_none());
        assert_eq!(
            daemon.reserved_joint_probe_pressure_age(retry_ns, true),
            Some(std::time::Duration::from_millis(100))
        );
        assert_eq!(
            daemon.reserved_joint_probe_pressure_age(retry_ns, false),
            None
        );
        assert_eq!(
            daemon.reserved_joint_probe_pressure_age(acquired_vm + 500_000_001, true),
            None
        );
        assert!(!daemon
            .runtime
            .has_eligible_reserved_joint_pressure(acquired_vm + 500_000_001,));
        assert!(!daemon
            .runtime
            .has_eligible_reserved_joint_pressure(slot.target_ns() + 400_000_001,));
        assert!(daemon.observe_reserved_joint_sample_with_clock(
            identity,
            retry_ns,
            Instant::now(),
            std::time::Duration::from_millis(100),
            |requested| {
                assert_eq!(requested, pid);
                Some((123, 0, 2_048))
            },
            || Some(retry_ns + 1_000_000),
        ));
        let after = daemon.runtime.publish_cycle(retry_ns + 1_000_000);
        assert_eq!(after.joint_resource_evidence.training_resolved, 1);
        assert_eq!(after.joint_resource_evidence.heldout_scored, 0);
        assert!(!after.joint_resource_evidence.causal_proof);
        assert!(!after.joint_resource_evidence.core_authority);
    }

    #[test]
    fn joint_resource_pair_respects_original_pressure_acquisition_age() {
        let world = world();
        let now = 200_000_000_000_u64;
        let entity = process_instance_id_precise(world.identity.daemon_epoch, 17, 123, 0).unwrap();
        for (pressure_age_ns, expected) in [
            (0, true),
            (400_000_000, true),
            (500_000_000, true),
            (500_000_001, false),
            (900_000_000, false),
        ] {
            let mut daemon = MachineUnderstandingDaemon::new(&world, 77, None);
            let identity = understanding_identity(&world);
            // This fixture measures physical VM age, not a workload phase
            // transition. Establish Idle BEFORE the oldest sampled pressure
            // so an earlier-episode signal is not implicitly relabeled Idle.
            assert!(daemon.runtime.begin_cycle(UnderstandingCycleInput {
                identity,
                now_host_ns: now - 1_000_000_000,
                workload: WorkloadClass::Idle,
                cycle_p95_ms: None,
                optional_work_allowed: true,
            }));
            assert!(daemon.runtime.begin_cycle(UnderstandingCycleInput {
                identity,
                now_host_ns: now,
                workload: WorkloadClass::Idle,
                cycle_p95_ms: None,
                optional_work_allowed: true,
            }));
            let mut pressure = daemon.fact(
                HOST_SOURCE,
                DESC_PRESSURE,
                EntityId(1),
                EntityKind::Host,
                FactValue::Scalar { value: 0.3 },
                ObservationQuality::Direct,
                now - pressure_age_ns,
                identity,
            );
            pressure.expires_host_ns = pressure.observed_host_ns.saturating_add(FACT_TTL_NS);
            assert!(matches!(
                daemon.runtime.ingest(&daemon.host_permit, pressure, now),
                IngestDisposition::Inserted | IngestDisposition::Updated
            ));
            let rss = daemon.fact(
                PROCESS_SOURCE,
                DESC_PROCESS_MEMORY,
                entity,
                EntityKind::ProcessInstance,
                FactValue::Count { value: 1024 },
                ObservationQuality::Direct,
                now,
                identity,
            );
            assert!(matches!(
                daemon.runtime.ingest(&daemon.process_permit, rss, now),
                IngestDisposition::Inserted | IngestDisposition::Updated
            ));
            assert_eq!(
                daemon.runtime.observe_joint_resources(entity, now),
                expected,
                "pressure acquisition age {pressure_age_ns}ns"
            );
        }
    }

    #[test]
    fn pending_joint_must_see_both_physical_samples_inside_frozen_future_window() {
        let world = world();
        let identity = understanding_identity(&world);
        let mut daemon = MachineUnderstandingDaemon::new(&world, 77, None);
        let entity = process_instance_id_precise(world.identity.daemon_epoch, 17, 123, 0).unwrap();
        let t = 200_000_000_000_u64;
        let begin = |daemon: &mut MachineUnderstandingDaemon, now: u64| {
            assert!(daemon.runtime.begin_cycle(UnderstandingCycleInput {
                identity,
                now_host_ns: now,
                workload: WorkloadClass::Idle,
                cycle_p95_ms: None,
                optional_work_allowed: true,
            }));
        };
        let push_pair =
            |daemon: &mut MachineUnderstandingDaemon, owner_ns: u64, pressure_ns: u64| -> bool {
                let pressure = daemon.fact(
                    HOST_SOURCE,
                    DESC_PRESSURE,
                    EntityId(1),
                    EntityKind::Host,
                    FactValue::Scalar { value: 0.3 },
                    ObservationQuality::Direct,
                    pressure_ns,
                    identity,
                );
                assert!(matches!(
                    daemon
                        .runtime
                        .ingest(&daemon.host_permit, pressure, owner_ns),
                    IngestDisposition::Inserted | IngestDisposition::Updated
                ));
                let rss = daemon.fact(
                    PROCESS_SOURCE,
                    DESC_PROCESS_MEMORY,
                    entity,
                    EntityKind::ProcessInstance,
                    FactValue::Count { value: 1024 },
                    ObservationQuality::Direct,
                    owner_ns,
                    identity,
                );
                assert!(matches!(
                    daemon.runtime.ingest(&daemon.process_permit, rss, owner_ns),
                    IngestDisposition::Inserted | IngestDisposition::Updated
                ));
                daemon.runtime.observe_joint_resources(entity, owner_ns)
            };
        begin(&mut daemon, t);
        assert!(push_pair(&mut daemon, t, t));

        // T+2.1s is inside target±400ms, and pressure age is only 490ms,
        // but the pressure acquisition occurred at target−790ms. It cannot
        // be presented as a valid prospective pressure outcome at T+2.1s.
        let candidate = t + 2_100_000_000;
        begin(&mut daemon, candidate);
        assert!(!push_pair(&mut daemon, candidate, candidate - 490_000_000));
        assert_eq!(
            daemon
                .runtime
                .publish_cycle(candidate)
                .joint_resource_evidence
                .training_resolved,
            0
        );

        // A real new VM sample in the frozen window plus a matching new
        // birth-scoped RSS read may resolve the same preissued future slot.
        let target = t + 2_400_000_000;
        begin(&mut daemon, target);
        assert!(push_pair(&mut daemon, target, target - 50_000_000));
        assert_eq!(
            daemon
                .runtime
                .publish_cycle(target)
                .joint_resource_evidence
                .training_resolved,
            1
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn joint_sampling_clock_kernel_rss_matches_current_birth() {
        let pid = std::process::id();
        let birth = ProcessIdentity::from_pid(pid).unwrap();
        let read = apollo_engine::engine::proc_taskinfo::resident_memory_with_birth;
        let (sec, usec, rss) = read(pid).unwrap();
        assert_eq!((sec, usec), (birth.start_sec, birth.start_usec));
        assert!(rss > 0);
        assert!(read(0).is_none());
        assert!(read(u32::MAX).is_none());
    }

    #[test]
    fn r94_sampling_health_uses_bounded_counts_without_leaking_pid_or_labels() {
        // Drive only the pure selector, not a host process scan. The real
        // daemon exports aggregate actual refresh/scheduled/verified counts
        // through existing RuntimeMetrics. A fixture does not prove coverage
        // of all OS processes or an independent outcome.
        let world = world();
        let mut daemon = MachineUnderstandingDaemon::new(&world, 77, None);
        let scope = ProcessSamplingScope {
            source_generation: daemon.process_generation,
            workload_id: understanding_identity(&world).world.workload_id,
            context_revision: understanding_identity(&world).context_revision,
            workload: WorkloadClass::Compiling,
        };
        let initial = 1_000_000_000;
        let (first, offset) = daemon
            .process_sampler
            .choose(128, 0, 8, initial, scope, |idx| idx as u32 + 100);
        assert_eq!(first.len(), 8);
        daemon
            .process_sampler
            .verified_identity(100, EntityId(912), initial);
        let (next, _) =
            daemon
                .process_sampler
                .choose(128, offset, 2, initial + 2_400_000_000, scope, |idx| {
                    idx as u32 + 100
                });
        assert_eq!(next.len(), 2);
        assert_eq!(next[0], first[0]);
        daemon
            .process_sampler
            .verified_identity(100, EntityId(912), initial + 2_400_000_000);
        let health = daemon.health();
        assert_eq!(health.process_sampling.refreshed_censuses, 2);
        assert_eq!(health.process_sampling.anchor_windows_started, 1);
        assert_eq!(health.process_sampling.anchor_scheduled, 1);
        assert_eq!(health.process_sampling.anchor_verified, 1);
        assert_eq!(health.process_sampling.anchor_missed, 0);
        let text = serde_json::to_string(&health.process_sampling).unwrap();
        assert!(!text.contains("912"));
        assert!(!text.contains("100"));
        assert!(!text.contains("pid"));
        assert!(!text.contains("name"));
    }

    #[test]
    fn r87c_nonrefreshed_a_b_a_cannot_launder_original_process_anchor() {
        // A fixed Source1 process cohort must follow actual owner-observed
        // workload transitions even when the cached sysinfo table does not
        // refresh during the intervening B episode. No host PID probe or
        // extra collector refresh is needed to detect this boundary.
        let world = world();
        let mut daemon = MachineUnderstandingDaemon::new(&world, 77, None);
        let now = 90_000_000_000;
        daemon.last_console_ns = now; // suppress optional /dev/console poll
        daemon.last_display_ns = now; // suppress CoreGraphics display poll
        daemon.last_launchd_request_ns = now; // no launchctl worker request
        daemon.last_research_ns = now;
        daemon.last_persist_ns = now;
        let scope = ProcessSamplingScope {
            source_generation: daemon.process_generation,
            workload_id: world.identity.workload_id,
            context_revision: understanding_identity(&world).context_revision,
            workload: WorkloadClass::Compiling,
        };
        let (original, offset) = daemon
            .process_sampler
            .choose(128, 0, 8, now, scope, |i| i as u32 + 100);
        assert_eq!(original[0], 0);
        daemon
            .process_sampler
            .verified_identity(100, EntityId(912), now);
        assert!(daemon.process_sampler.anchored());
        daemon.last_process_sampling_workload =
            Some((WorkloadClass::Compiling, world.identity.workload_id));
        // Both of these world ticks are accepted, but NEITHER is a process
        // refresh; the world hash remains the same while class changes.
        let _ = daemon.tick(
            &world,
            &System::new(),
            false,
            &capabilities(),
            None,
            None,
            WorkloadClass::Idle,
            true,
            now + 300_000_000,
        );
        assert!(!daemon.process_sampler.anchored());
        assert_eq!(daemon.process_sampler.stats().anchor_retired, 1);
        let _ = daemon.tick(
            &world,
            &System::new(),
            false,
            &capabilities(),
            None,
            None,
            WorkloadClass::Compiling,
            true,
            now + 600_000_000,
        );
        assert!(!daemon.process_sampler.anchored());
        // On the next refreshed table there must be a NEW bounded window,
        // not the old A cohort pretending that B never happened.
        let (new, _) =
            daemon
                .process_sampler
                .choose(128, offset, 2, now + 2_400_000_000, scope, |i| {
                    i as u32 + 100
                });
        assert_eq!(new.len(), 2);
        assert_ne!(new[0], original[0]);
        daemon.process_sampler.verified_identity(
            100 + new[0] as u32,
            EntityId(999),
            now + 2_400_000_000,
        );
        assert!(daemon.process_sampler.anchored());
        let stats = daemon.process_sampler.stats();
        assert_eq!(stats.anchor_windows_started, 2);
        assert_eq!(stats.anchor_retired, 1);
        assert_eq!(stats.anchor_verified, 0);
    }

    #[test]
    fn r73b_dequeued_worker_event_without_owner_clock_taints_begin_and_terminal() {
        // No launchctl or host-clock call: inject both missing owner-stamp
        // paths and ensure a dequeued event cannot be silently discarded.
        let initial = world();
        let mut runtime = MachineUnderstandingRuntime::new(
            understanding_identity(&initial),
            UnderstandingOrigin {
                installation_id: 99,
                schema_version: 1,
            },
        );
        let _permit = runtime
            .authorize_source(LAUNCHD_SOURCE, 1, 1, &[DESC_LAUNCHD_RUNNING], true)
            .unwrap();
        assert_eq!(
            technical_owner_receipt_or_loss(&mut runtime, Some(88)),
            Some(88)
        );
        assert_eq!(technical_owner_receipt_or_loss(&mut runtime, None), None);
        assert_eq!(technical_owner_receipt_or_loss(&mut runtime, Some(0)), None);
        let snapshot = runtime.publish_cycle(100);
        assert_eq!(
            snapshot.technical_task_evidence.event_delivery_loss_count,
            2
        );
        assert!(!snapshot.technical_task_evidence.complete_event_stream);
        assert_eq!(
            snapshot.technical_task_evidence.heldout_prequential_scored,
            0
        );
    }

    #[test]
    fn r15_existing_network_world_sample_is_proxy_only_and_expires_without_direct_authority() {
        let mut world = world().with_network(Some(
            apollo_engine::engine::network_flow::NetworkWorldObservation {
                active: true,
                inferred: true,
                sample_fresh: true,
                traffic_bps: 98_765,
                ..Default::default()
            },
        ));
        let mut daemon = MachineUnderstandingDaemon::new(&world, 77, None);
        let now = 1_000_000_000;
        let view = daemon.tick(
            &world,
            &System::new(),
            false,
            &capabilities(),
            None,
            None,
            WorkloadClass::Browsing,
            true,
            now,
        );
        let claims = view.answer_at(UnderstandingQuery::Inventory, now);
        let traffic = claims
            .answer
            .claims
            .iter()
            .find(|claim| {
                claim.source == Some(NETWORK_PROXY_SOURCE)
                    && claim.descriptor == Some(DESC_NETWORK_BYTES_PER_SEC)
            })
            .expect("fresh read-only network proxy reported with source");
        assert_eq!(traffic.quality, ObservationQuality::Proxy);
        assert_eq!(
            traffic.unit,
            Some(apollo_engine::engine::machine_understanding::Unit::BytesPerSecond)
        );
        assert!(matches!(traffic.value, Some(FactValue::Scalar { value }) if value == 98_765.0));
        assert_eq!(
            view.coverage.get(&NETWORK_PROXY_SOURCE),
            Some(&SourceStatus::Stale)
        );
        assert!(!daemon.runtime.is_current_direct_producer(
            NETWORK_PROXY_SOURCE,
            daemon.network_proxy_generation,
            &[DESC_NETWORK_BYTES_PER_SEC]
        ));
        assert!(!daemon.runtime.investigate_underperforming_forecast(now));
        assert_eq!(view.self_model.verified_benefit, None);

        // A world without a fresh sample MUST NOT insert a synthetic zero,
        // renew TTL, or pretend the proxy producer was Direct/Verified.
        world.network = None;
        world.identity.revision += 1;
        let expired_at = now + FACT_TTL_NS + 1;
        let stale = daemon.tick(
            &world,
            &System::new(),
            false,
            &capabilities(),
            None,
            None,
            WorkloadClass::Browsing,
            true,
            expired_at,
        );
        let after = stale.answer_at(UnderstandingQuery::Inventory, expired_at);
        assert!(!after.answer.claims.iter().any(|claim| {
            claim.source == Some(NETWORK_PROXY_SOURCE)
                && claim.descriptor == Some(DESC_NETWORK_BYTES_PER_SEC)
        }));
        assert_ne!(
            stale.coverage.get(&NETWORK_PROXY_SOURCE),
            Some(&SourceStatus::Verified)
        );
    }

    #[test]
    fn f08_owner_only_republish_never_renews_machine_observation_watermark() {
        let world = world();
        let mut daemon = MachineUnderstandingDaemon::new(&world, 77, None);
        let initial = daemon.health();
        assert_eq!(initial.model_watermark_host_ns, None);
        assert_eq!(initial.model_daemon_epoch, None);
        let now = apollo_engine::engine::daemon_helpers::shared_host_monotonic_ns()
            .expect("monotonic clock available");
        let _ = daemon.tick(
            &world,
            &System::new(),
            false,
            &capabilities(),
            Some(0.2),
            Some(30.0),
            WorkloadClass::Idle,
            false,
            now,
        );
        let sampled = daemon.health();
        assert_eq!(sampled.model_watermark_host_ns, Some(now));
        assert_eq!(
            sampled.model_daemon_epoch,
            Some(world.identity.daemon_epoch)
        );

        // An owner-only publication at T+10s must retire expired evidence
        // without rewriting the observation timestamp from the last world
        // tick. The old snapshot remains immutable and historical.
        let original = Arc::clone(&daemon.current);
        assert_eq!(original.watermark_ns, now);
        daemon.republish_owner_only(now + 10_000_000_000);
        assert_eq!(daemon.current.watermark_ns, now);
        assert_eq!(
            daemon.runtime.snapshot().watermark_ns,
            daemon.current.watermark_ns
        );
        assert!(Arc::ptr_eq(&daemon.current, &daemon.runtime.snapshot()));
        assert_eq!(original.watermark_ns, now);
        let after_owner_republish = daemon.health();
        assert_eq!(after_owner_republish.model_watermark_host_ns, Some(now));
        assert_eq!(
            after_owner_republish.model_daemon_epoch,
            Some(world.identity.daemon_epoch)
        );
        assert_eq!(
            daemon.current.watermark_ns,
            after_owner_republish.model_watermark_host_ns.unwrap()
        );
        let stale = daemon
            .current
            .answer_at(UnderstandingQuery::Inventory, now + 10_000_000_000);
        assert!(
            stale.answer.missing.iter().any(|gap| matches!(
                gap,
                apollo_engine::engine::machine_understanding::CoverageGap::Stale
            )),
            "owner-only publication cannot refresh the last world observation"
        );
        assert!(stale.answer.claims.is_empty());
        assert!(
            stale.entities.is_empty(),
            "expired Direct entities must be retired"
        );
        let untrusted_raw =
            apollo_engine::engine::machine_understanding::MachineUnderstandingHealth::from_snapshot(
                &daemon.current,
            );
        assert_eq!(untrusted_raw.model_watermark_host_ns, None);
        assert_eq!(untrusted_raw.model_daemon_epoch, None);
    }

    #[test]
    fn t04_owner_only_before_first_world_sample_cannot_mint_fresh_snapshot() {
        let world = world();
        let mut daemon = MachineUnderstandingDaemon::new(&world, 77, None);
        assert_eq!(daemon.last_world_sample_host_ns, None);
        let now = apollo_engine::engine::daemon_helpers::shared_host_monotonic_ns()
            .expect("monotonic clock available");

        // Administrative publishing is allowed without a new observed-world
        // cycle, but it must not create a fresh technical observation from
        // the publication clock, even when the underlying runtime can emit
        // an empty snapshot.
        daemon.republish_owner_only(now);
        assert_eq!(daemon.current.watermark_ns, 0);
        assert_eq!(
            daemon.runtime.snapshot().watermark_ns,
            daemon.current.watermark_ns
        );
        assert!(Arc::ptr_eq(&daemon.current, &daemon.runtime.snapshot()));
        assert_eq!(daemon.health().model_watermark_host_ns, None);
        let answer = daemon.current.answer_at(UnderstandingQuery::Inventory, now);
        assert!(answer.answer.claims.is_empty());
        assert!(answer.answer.missing.iter().any(|gap| matches!(
            gap,
            apollo_engine::engine::machine_understanding::CoverageGap::Stale
        )));
    }

    #[test]
    fn g13_silent_producers_are_retired_once_per_absence_and_rearmed_on_renewal() {
        let world = world();
        let mut daemon = MachineUnderstandingDaemon::new(&world, 77, None);
        let now = apollo_engine::engine::daemon_helpers::shared_host_monotonic_ns()
            .expect("monotonic clock");
        assert!(daemon.report_console_absence_once(now));
        assert!(daemon.report_display_absence_once(now));
        // This is a deterministic O(1) idempotence assertion, not a timing
        // benchmark or actual physical console/display hotplug test.
        assert!(!daemon.report_console_absence_once(now + 1));
        assert!(!daemon.report_display_absence_once(now + 1));
        assert!(daemon.console_silence_reported);
        assert!(daemon.display_silence_reported);

        // Real successful sampling clears the corresponding adapter latch.
        daemon.console_silence_reported = false;
        daemon.display_silence_reported = false;
        assert!(daemon.report_console_absence_once(now + 2));
        assert!(daemon.report_display_absence_once(now + 2));
        assert!(!daemon.report_console_absence_once(now + 3));
        assert!(!daemon.report_display_absence_once(now + 3));

        // New permit generation must never inherit the old generation's
        // 'already retired' status, even if the machine remains headless.
        daemon.renew_sources(understanding_identity(&world));
        assert!(!daemon.console_silence_reported);
        assert!(!daemon.display_silence_reported);
        assert!(daemon.report_console_absence_once(now + 4));
        assert!(daemon.report_display_absence_once(now + 4));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn i02_i03_i06_i09_i11_launchd_empty_census_and_failed_scan_provenance_are_honest() {
        let world = world();
        let caps = capabilities();
        let system = System::new();
        let now = apollo_engine::engine::daemon_helpers::shared_host_monotonic_ns().unwrap();
        let birth = ProcessIdentity::from_pid(std::process::id()).unwrap();
        let mut daemon = MachineUnderstandingDaemon::new(&world, 77, None);
        daemon.last_launchd_request_ns = now; // no actual launchctl request
        let observed = daemon.tick(
            &world,
            &system,
            false,
            &caps,
            Some(0.2),
            Some(30.0),
            WorkloadClass::Idle,
            false,
            now,
        );
        let identity = observed.identity;
        let job = ServiceJob {
            pid: birth.pid,
            birth_sec: birth.start_sec,
            birth_usec: birth.start_usec,
            label: "com.apollo.i03-synthetic-existing".into(),
            observed_ns: now + 1,
            observed_identity: identity,
        };
        let valid_scan = |clock: u64| ServiceScan {
            identity,
            requested_ns: clock,
            sampled_ns: clock,
            jobs: vec![ServiceJob {
                observed_ns: clock,
                ..job.clone()
            }],
            expected_running: 1,
            failed: false,
        };
        // A genuine, positive census is not the same as a verified PID.
        // Even with pending jobs a refresh must NOT count a Partial source.
        daemon.accept_launchd_scan(valid_scan(now + 1), identity, now + 1);
        let queued = daemon.runtime.publish_cycle(now + 1);
        assert_eq!(
            queued.coverage.get(&LAUNCHD_SOURCE),
            Some(&SourceStatus::ProducerSilent)
        );
        assert_eq!(
            queued
                .source_census
                .get(&LAUNCHD_SOURCE)
                .unwrap()
                .expected_entities,
            1
        );
        assert_eq!(
            queued
                .source_census
                .get(&LAUNCHD_SOURCE)
                .unwrap()
                .observed_entities,
            0
        );
        assert!(queued.service_labels.is_empty());
        daemon.ingest_one_launchd_service(identity, now + 1);
        let direct = daemon.runtime.publish_cycle(now + 1);
        assert_eq!(
            direct.coverage.get(&LAUNCHD_SOURCE),
            Some(&SourceStatus::Partial)
        );
        assert_eq!(direct.service_labels.len(), 1);

        let mut foreign_identity = identity;
        foreign_identity.world.daemon_epoch += 1;
        daemon.launchd_pending.push_back(job.clone());
        let remaining = daemon.launchd_pending.len();
        daemon.accept_launchd_scan(
            ServiceScan {
                identity: foreign_identity,
                requested_ns: now + 2,
                sampled_ns: 0,
                jobs: Vec::new(),
                expected_running: 0,
                failed: true,
            },
            identity,
            now + 2,
        );
        // A delayed old-generation failed sample may NOT retire current
        // labels, clear the queue or erase the current census.
        let after_foreign = daemon.runtime.publish_cycle(now + 2);
        assert_eq!(
            after_foreign.coverage.get(&LAUNCHD_SOURCE),
            Some(&SourceStatus::Partial)
        );
        assert_eq!(after_foreign.service_labels.len(), 1);
        assert_eq!(daemon.launchd_pending.len(), remaining);
        assert_eq!(
            after_foreign
                .source_census
                .get(&LAUNCHD_SOURCE)
                .unwrap()
                .expected_entities,
            1
        );
        daemon.accept_launchd_scan(
            ServiceScan {
                identity,
                requested_ns: (now + 2).saturating_sub(SERVICE_REFRESH_NS + 1),
                sampled_ns: 0,
                jobs: Vec::new(),
                expected_running: 0,
                failed: true,
            },
            identity,
            now + 2,
        );
        assert_eq!(daemon.launchd_pending.len(), remaining);
        assert_eq!(
            daemon.runtime.publish_cycle(now + 2).service_labels.len(),
            1
        );

        // A recent and successfully observed zero namespace is real census
        // evidence (0/0), not a failed query and not a Direct running fact.
        daemon.accept_launchd_scan(
            ServiceScan {
                identity,
                requested_ns: now + 3,
                sampled_ns: now + 3,
                jobs: Vec::new(),
                expected_running: 0,
                failed: false,
            },
            identity,
            now + 3,
        );
        let empty = daemon.runtime.publish_cycle(now + 3);
        assert!(daemon.launchd_pending.is_empty());
        assert!(empty.service_labels.is_empty());
        assert!(!empty
            .query_claims
            .iter()
            .any(|claim| claim.source == Some(LAUNCHD_SOURCE)));
        assert_eq!(
            empty.coverage.get(&LAUNCHD_SOURCE),
            Some(&SourceStatus::ProducerSilent)
        );
        let zero = empty.source_census.get(&LAUNCHD_SOURCE).unwrap();
        assert_eq!((zero.expected_entities, zero.observed_entities), (0, 0));
        assert_eq!(zero.observed_at_host_ns, now + 3);

        // A new independently verified Direct fact is still allowed to
        // recover Partial after the observed-zero census.
        daemon.accept_launchd_scan(valid_scan(now + 4), identity, now + 4);
        daemon.ingest_one_launchd_service(identity, now + 4);
        assert_eq!(
            daemon
                .runtime
                .publish_cycle(now + 4)
                .coverage
                .get(&LAUNCHD_SOURCE),
            Some(&SourceStatus::Partial)
        );
        // Unlike a stale failure, a genuine current-context failed sample
        // must remove BOTH old claims and their once-valid census.
        daemon.accept_launchd_scan(
            ServiceScan {
                identity,
                requested_ns: now + 5,
                sampled_ns: 0,
                jobs: Vec::new(),
                expected_running: 0,
                failed: true,
            },
            identity,
            now + 5,
        );
        let failed = daemon.runtime.publish_cycle(now + 5);
        assert_eq!(
            failed.coverage.get(&LAUNCHD_SOURCE),
            Some(&SourceStatus::ProducerSilent)
        );
        assert!(failed.service_labels.is_empty());
        assert!(!failed.source_census.contains_key(&LAUNCHD_SOURCE));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn launchd_cached_verified_birth_joins_real_graph_as_partial_without_shell_in_hot_loop() {
        let world = world();
        let caps = capabilities();
        let system = System::new();
        let now = apollo_engine::engine::daemon_helpers::shared_host_monotonic_ns().unwrap();
        let birth = ProcessIdentity::from_pid(std::process::id()).unwrap();
        let mut daemon = MachineUnderstandingDaemon::new(&world, 77, None);
        daemon.last_launchd_request_ns = now; // no launchctl spawned by this test
        daemon.launchd_pending.push_back(ServiceJob {
            pid: birth.pid,
            birth_sec: birth.start_sec,
            birth_usec: birth.start_usec,
            label: "com.apollo.synthetic-current-test".to_string(),
            observed_ns: now,
            observed_identity: understanding_identity(&world),
        });
        daemon.runtime.set_source_census(LAUNCHD_SOURCE, 12, now);
        let view = daemon.tick(
            &world,
            &system,
            false,
            &caps,
            Some(0.2),
            Some(30.0),
            WorkloadClass::Idle,
            true,
            now,
        );
        assert_eq!(view.service_labels.len(), 1);
        assert_eq!(view.service_labels[0].observed_ns, now);
        assert_eq!(
            view.service_labels[0].label,
            "com.apollo.synthetic-current-test"
        );
        assert_eq!(
            view.coverage.get(&LAUNCHD_SOURCE),
            Some(&SourceStatus::Partial)
        );
        assert_eq!(
            view.source_census
                .get(&LAUNCHD_SOURCE)
                .unwrap()
                .expected_entities,
            12
        );
        assert_eq!(
            view.source_census
                .get(&LAUNCHD_SOURCE)
                .unwrap()
                .observed_entities,
            1
        );
        assert_eq!(
            view.answer_at(
                apollo_engine::engine::machine_understanding::UnderstandingQuery::Inventory,
                now + 6_000_000_000,
            )
            .service_labels
            .len(),
            0
        ); // stale publisher cannot claim a live service
        daemon.launchd_pending.push_back(ServiceJob {
            pid: birth.pid,
            birth_sec: birth.start_sec,
            birth_usec: birth.start_usec + 1,
            label: "com.apollo.invalid-birth".to_string(),
            observed_ns: now,
            observed_identity: understanding_identity(&world),
        });
        let next = daemon.tick(
            &world,
            &system,
            false,
            &caps,
            Some(0.2),
            Some(30.0),
            WorkloadClass::Idle,
            true,
            now + 100_000_000,
        );
        assert_eq!(next.service_labels.len(), 1); // PID birth mismatch refused
        daemon.launchd_pending.push_back(ServiceJob {
            pid: birth.pid,
            birth_sec: birth.start_sec,
            birth_usec: birth.start_usec,
            label: "com.apollo.stale-already".to_string(),
            observed_ns: now.saturating_sub(6_000_000_000),
            observed_identity: understanding_identity(&world),
        });
        let after = daemon.tick(
            &world,
            &system,
            false,
            &caps,
            Some(0.2),
            Some(30.0),
            WorkloadClass::Idle,
            true,
            now + 200_000_000,
        );
        assert_eq!(after.service_labels.len(), 1); // no fake fresh stamp from old scan
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn launchd_batch_drains_all_cached_jobs_before_expiry_and_fails_closed_on_loss() {
        let world = world();
        let caps = capabilities();
        let system = System::new();
        let now = apollo_engine::engine::daemon_helpers::shared_host_monotonic_ns().unwrap();
        let birth = ProcessIdentity::from_pid(std::process::id()).unwrap();
        let mut daemon = MachineUnderstandingDaemon::new(&world, 77, None);
        daemon.last_launchd_request_ns = now;
        for index in 0..32 {
            daemon.launchd_pending.push_back(ServiceJob {
                pid: birth.pid,
                birth_sec: birth.start_sec,
                birth_usec: birth.start_usec,
                label: format!("com.apollo.sample{index}"),
                observed_ns: now,
                observed_identity: understanding_identity(&world),
            });
        }
        daemon.runtime.set_source_census(LAUNCHD_SOURCE, 60, now);
        for index in 0..8 {
            let at = now + index * 300_000_000;
            let snapshot = daemon.tick(
                &world,
                &system,
                false,
                &caps,
                Some(0.2),
                Some(30.0),
                WorkloadClass::Idle,
                true,
                at,
            );
            assert_eq!(snapshot.service_labels.len(), (index as usize + 1) * 4);
        }
        assert_eq!(daemon.current.service_labels.len(), 32);
        daemon
            .runtime
            .mark_producer_silent(LAUNCHD_SOURCE, now + 3_000_000_000);
        let stopped = daemon.runtime.publish_cycle(now + 3_000_000_000);
        assert!(stopped.service_labels.is_empty());
        assert_eq!(
            stopped.coverage.get(&LAUNCHD_SOURCE),
            Some(&SourceStatus::ProducerSilent)
        );
        daemon.launchd_pending.push_back(ServiceJob {
            pid: birth.pid,
            birth_sec: birth.start_sec,
            birth_usec: birth.start_usec,
            label: "com.apollo.recovered".into(),
            observed_ns: now + 3_000_000_000,
            observed_identity: understanding_identity(&world),
        });
        let recovered = daemon.tick(
            &world,
            &system,
            false,
            &caps,
            Some(0.2),
            Some(30.0),
            WorkloadClass::Idle,
            true,
            now + 3_100_000_000,
        );
        assert_eq!(recovered.service_labels.len(), 1);
        assert_eq!(
            recovered.coverage.get(&LAUNCHD_SOURCE),
            Some(&SourceStatus::Partial)
        );
        let expired = recovered.answer_at(UnderstandingQuery::Inventory, now + 8_050_000_000);
        assert!(expired.service_labels.is_empty());
    }

    #[test]
    fn actual_local_process_observation_reaches_query_and_unified_core_without_actions() {
        // A LOCAL in-process E2E: real sysinfo census + kernel PID identity,
        // no daemon startup, shared /tmp output, root or production socket.
        let system = System::new_all();
        let self_pid = std::process::id();
        let process = system
            .process(sysinfo::Pid::from_u32(self_pid))
            .expect("the running test process is in sysinfo census");
        let birth = ProcessIdentity::from_pid(self_pid).expect("kernel birth identity");
        assert!(birth.start_sec.abs_diff(process.start_time()) <= 1);
        let entity =
            process_instance_id_precise(1122, self_pid, birth.start_sec, birth.start_usec).unwrap();
        let mut indices: Vec<_> = system.processes().keys().copied().collect();
        indices.sort_unstable_by_key(|pid| pid.as_u32());
        let index = indices
            .iter()
            .position(|pid| pid.as_u32() == self_pid)
            .unwrap();
        let world = world();
        let caps = capabilities();
        let mut daemon = MachineUnderstandingDaemon::new(&world, 77, None);
        daemon.process_offset = index;
        let now = apollo_engine::engine::daemon_helpers::shared_host_monotonic_ns()
            .expect("macOS host monotonic");
        let snapshot = daemon.tick(
            &world,
            &system,
            true,
            &caps,
            Some(0.21),
            Some(34.0),
            WorkloadClass::Compiling,
            true,
            now,
        );
        assert!(snapshot
            .entities
            .iter()
            .any(|node| node.id == entity && node.kind == EntityKind::ProcessInstance));
        assert_eq!(
            snapshot.coverage.get(&PROCESS_SOURCE),
            Some(&if system.processes().len() > MAX_PROCESSES_PER_REFRESH {
                SourceStatus::Partial
            } else {
                SourceStatus::Verified
            })
        );
        let reply = snapshot.answer_at(
            UnderstandingQuery::ExplainEntity {
                entity,
                max_hops: 0,
            },
            apollo_engine::engine::daemon_helpers::shared_host_monotonic_ns().unwrap(),
        );
        assert!(reply.answer.claims.iter().any(|claim| {
            claim.entity == Some(entity)
                && claim.descriptor == Some(DESC_PROCESS_MEMORY)
                && claim.source == Some(PROCESS_SOURCE)
                && claim.quality == ObservationQuality::Direct
        }));
        // A native RSS read completed after the world-sample timestamp.
        // The historical owner clock must not see it as a preexisting fact.
        let earlier = snapshot.answer_at(
            UnderstandingQuery::ExplainEntity {
                entity,
                max_hops: 0,
            },
            now,
        );
        assert!(!earlier.answer.claims.iter().any(|claim| {
            claim.entity == Some(entity) && claim.descriptor == Some(DESC_PROCESS_MEMORY)
        }));
        assert!(snapshot.self_model.own_rss_bytes.is_some());
        assert!(snapshot
            .episodes
            .iter()
            .any(|episode| { episode.workload == WorkloadClass::Compiling }));
        let unified = UnifiedState::encode(
            &world,
            &caps,
            UnifiedStateInputs {
                generation: GenerationId(0),
                understanding: Some(daemon.projection()),
                ..UnifiedStateInputs::default()
            },
        )
        .unwrap();
        assert!(unified.machine_understanding().is_some());
        let result = CognitiveRuntime::new(CognitiveRollout::Active).decide(CognitiveRequest {
            state: Some(unified),
            ..CognitiveRequest::default()
        });
        assert!(result
            .plan
            .as_ref()
            .is_none_or(|plan| plan.decisions.is_empty()));
        assert_eq!(result.status.machine_understanding_seen, 1);
        assert_eq!(result.status.machine_understanding_demotions, 0);
        assert_eq!(result.status.effects, 0);
    }

    #[test]
    fn native_rss_followup_between_censuses_is_bounded_and_not_a_new_census() {
        let system = System::new_all();
        let world = world();
        let caps = capabilities();
        let pid = std::process::id();
        let mut indices = system.processes().keys().copied().collect::<Vec<_>>();
        indices.sort_unstable_by_key(|item| item.as_u32());
        let self_index = indices
            .iter()
            .position(|item| item.as_u32() == pid)
            .unwrap();
        let mut daemon = MachineUnderstandingDaemon::new(&world, 77, None);
        daemon.process_offset = self_index;
        let first = apollo_engine::engine::daemon_helpers::shared_host_monotonic_ns().unwrap();
        daemon.tick(
            &world,
            &system,
            true,
            &caps,
            Some(0.21),
            Some(30.0),
            WorkloadClass::Compiling,
            true,
            first,
        );
        let before = daemon.process_sampler.stats();
        assert_eq!(before.refreshed_censuses, 1);
        assert!(before.direct_rss_ingested > 0, "real native self RSS");
        let second = apollo_engine::engine::daemon_helpers::shared_host_monotonic_ns().unwrap();
        daemon.tick(
            &world,
            &system,
            false,
            &caps,
            Some(0.21),
            Some(30.0),
            WorkloadClass::Compiling,
            true,
            second,
        );
        let after = daemon.process_sampler.stats();
        assert_eq!(
            after.refreshed_censuses, 1,
            "cached inventory is NOT a census"
        );
        assert_eq!(after.cached_native_windows, 1);
        assert!(after.direct_rss_ingested > before.direct_rss_ingested);
        let third = apollo_engine::engine::daemon_helpers::shared_host_monotonic_ns().unwrap();
        daemon.tick(
            &world,
            &system,
            false,
            &caps,
            Some(0.21),
            Some(30.0),
            WorkloadClass::Compiling,
            true,
            third,
        );
        assert_eq!(
            daemon.process_sampler.stats().cached_native_windows,
            1,
            "bounded minimum acquisition cadence"
        );
        let mut denied = MachineUnderstandingDaemon::new(&world, 77, None);
        denied.tick(
            &world,
            &system,
            true,
            &caps,
            Some(0.21),
            Some(30.0),
            WorkloadClass::Compiling,
            false,
            third,
        );
        let before_denial = denied.process_sampler.stats();
        let fourth = apollo_engine::engine::daemon_helpers::shared_host_monotonic_ns().unwrap();
        denied.tick(
            &world,
            &system,
            false,
            &caps,
            Some(0.21),
            Some(30.0),
            WorkloadClass::Compiling,
            false,
            fourth,
        );
        let after_denial = denied.process_sampler.stats();
        assert_eq!(after_denial.cached_native_windows, 0);
        assert_eq!(
            after_denial.identity_probes_selected,
            before_denial.identity_probes_selected
        );
        assert_eq!(after_denial.direct_rss_ingested, 0);
        assert_eq!(after_denial.optional_denied_censuses, 1);
    }

    #[test]
    fn skipped_real_process_refresh_is_not_a_fabricated_exit() {
        let system = System::new_all();
        let world = world();
        let caps = capabilities();
        let mut daemon = MachineUnderstandingDaemon::new(&world, 77, None);
        let now = apollo_engine::engine::daemon_helpers::shared_host_monotonic_ns().unwrap();
        daemon.tick(
            &world,
            &system,
            true,
            &caps,
            Some(0.2),
            Some(30.0),
            WorkloadClass::Idle,
            true,
            now,
        );
        let before = daemon.runtime.snapshot().entities.clone();
        assert!(!before.is_empty());
        daemon.tick(
            &world,
            &system,
            false,
            &caps,
            Some(0.2),
            Some(30.0),
            WorkloadClass::Idle,
            false,
            now.saturating_add(100_000_000),
        );
        let after = daemon.runtime.snapshot().entities.clone();
        assert!(before.iter().all(|entity| after
            .iter()
            .any(|other| { entity.id == other.id && entity.kind == other.kind })));
    }

    #[test]
    fn console_context_change_invalidates_old_process_scope_without_new_world_revision() {
        let system = System::new_all();
        let world = world();
        let caps = capabilities();
        let mut daemon = MachineUnderstandingDaemon::new(&world, 77, None);
        // The sampler probes at most two PIDs on a display-refresh cycle.
        // Position the deterministic window on this actual test process.
        let mut pids = system.processes().keys().copied().collect::<Vec<_>>();
        pids.sort_unstable_by_key(|pid| pid.as_u32());
        daemon.process_offset = pids
            .iter()
            .position(|pid| pid.as_u32() == std::process::id())
            .expect("self PID in census");
        let now = apollo_engine::engine::daemon_helpers::shared_host_monotonic_ns().unwrap();
        let before = daemon.tick(
            &world,
            &system,
            true,
            &caps,
            Some(0.2),
            Some(30.0),
            WorkloadClass::Browsing,
            true,
            now,
        );
        assert!(before
            .entities
            .iter()
            .any(|entity| entity.kind == EntityKind::ProcessInstance));
        let earlier_context = before.identity.context_revision;
        // A synthetic console-user switch is independent of the existing
        // WorldState foreground revision. No actual login state is changed.
        daemon.console_context_revision += 1;
        daemon.last_console_ns = now;
        let after = daemon.tick(
            &world,
            &system,
            false,
            &caps,
            Some(0.2),
            Some(30.0),
            WorkloadClass::Browsing,
            false,
            now + 100_000_000,
        );
        assert_eq!(after.identity.context_revision, earlier_context + 1);
        assert_eq!(
            after.identity.world.revision,
            before.identity.world.revision
        );
        assert!(!after
            .entities
            .iter()
            .any(|entity| entity.kind == EntityKind::ProcessInstance));
        assert!(after
            .answer(UnderstandingQuery::CurrentWorkflow)
            .answer
            .claims
            .iter()
            .all(|claim| claim.descriptor != Some(DESC_PROCESS_CPU)));
    }

    #[test]
    fn console_presence_claim_is_boolean_without_serialized_uid() {
        let system = System::new_all();
        let world = world();
        let caps = capabilities();
        let mut daemon = MachineUnderstandingDaemon::new(&world, 77, None);
        let now = apollo_engine::engine::daemon_helpers::shared_host_monotonic_ns().unwrap();
        let snapshot = daemon.tick(
            &world,
            &system,
            false,
            &caps,
            Some(0.2),
            Some(30.0),
            WorkloadClass::Unknown,
            false,
            now,
        );
        let claims = snapshot
            .answer(UnderstandingQuery::ExplainEntity {
                entity: EntityId(2),
                max_hops: 0,
            })
            .answer
            .claims;
        let console = claims
            .iter()
            .find(|claim| claim.descriptor == Some(DESC_CONSOLE_SESSION));
        if read_console_uid().is_some() {
            let claim = console.expect("console sample must have a direct source");
            assert_eq!(claim.source, Some(CONSOLE_SOURCE));
            assert_eq!(claim.value, Some(FactValue::State { value: 1 }));
        } else {
            assert!(console.is_none());
            assert_eq!(
                snapshot.coverage.get(&CONSOLE_SOURCE),
                Some(&SourceStatus::ProducerSilent)
            );
        }
    }

    #[test]
    fn native_source1_cached_opportunity_remains_bounded_while_joint_owns_separate_pid() {
        assert_eq!(cached_native_source1_budget(false), 2);
        assert_eq!(cached_native_source1_budget(true), 1);
        let mut sampler =
            apollo_engine::engine::machine_understanding::BoundedProcessSampler::default();
        let scope = ProcessSamplingScope {
            source_generation: 1,
            workload_id: 3,
            context_revision: 1,
            workload: WorkloadClass::Compiling,
        };
        let pids = [101, 102, 103, 104];
        let base = 20_000_000_000;
        sampler.choose(pids.len(), 0, 2, base, scope, |index| pids[index]);
        sampler.verified_identity(101, EntityId(10), base);
        let (chosen, _) = sampler.choose_cached_excluding_pid(
            pids.len(),
            0,
            cached_native_source1_budget(true),
            base + CACHED_NATIVE_SAMPLE_INTERVAL_NS,
            scope,
            101,
            |index| pids[index],
        );
        assert_eq!(chosen.len(), 1);
        assert_ne!(pids[chosen[0]], 101);
        assert_eq!(
            chosen.len() + usize::from(true),
            2,
            "exactly one fair Source1 and one reserved Joint native RSS slot"
        );
        assert_eq!(sampler.stats().refreshed_censuses, 1);
        assert_eq!(sampler.stats().cached_native_windows, 1);
    }
}

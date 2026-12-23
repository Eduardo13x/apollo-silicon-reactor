use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Arc;

use super::expansion::{ResearchCompletion, ResearchTerminal};
use super::forecast::ForecastBook;
use super::forecast::ObservationAdmissionProposal;
use super::investigation::{InvestigationBook, InvestigationSummary, TransferVerdict};
use super::joint_resources::{
    JointResourceBook, JointResourceCensor, JointResourcePair, JointResourceSampleWindow,
};
use super::technical_tasks::{TechnicalTaskBook, TechnicalTaskTerminal, TECHNICAL_TASK_TTL_NS};
use super::types::*;
use crate::engine::cognitive_generation::UnderstandingAdmissionReceipt;
use crate::engine::rsi::GenerationId;

/// Unforgeable in-process producer capability. A raw source number, external
/// IPC payload, TCC flag or claimed PID cannot create one.
#[derive(Debug, Clone)]
pub struct ProducerPermit(Arc<ProducerRegistration>);

impl ProducerPermit {
    pub(crate) fn same_instance(&self, other: &ProducerPermit) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
    pub(crate) fn authenticates_proposal(&self, proposal: &ObservationAdmissionProposal) -> bool {
        self.0.source == proposal.source
            && self.0.generation == proposal.source_generation
            && self.0.daemon_epoch == proposal.identity.world.daemon_epoch
            && self.0.consent_revision == proposal.identity.consent_revision
            && self.0.capability_revision == proposal.identity.world.capability_revision
            && self.0.session_revision == proposal.identity.world.session_revision
            && self.0.topology_revision == proposal.identity.topology_revision
            && self.0.direct
            && self.0.descriptors.contains(&proposal.candidate.descriptor)
    }
}

#[derive(Debug)]
struct ProducerRegistration {
    source: SourceId,
    generation: u64,
    daemon_epoch: u64,
    consent_revision: u64,
    capability_revision: u64,
    session_revision: u64,
    topology_revision: u64,
    descriptors: BTreeSet<DescriptorId>,
    direct: bool,
}

/// One writer. Snapshots are immutable and queries cannot modify live state.
/// The runtime performs no I/O, no OS calls and no actuation.
pub struct MachineUnderstandingRuntime {
    origin: UnderstandingOrigin,
    identity: UnderstandingIdentity,
    descriptors: BTreeMap<DescriptorId, FactDescriptor>,
    producers: BTreeMap<SourceId, Arc<ProducerRegistration>>,
    source_status: BTreeMap<SourceId, SourceStatus>,
    source_expected: BTreeMap<SourceId, (u32, u64)>,
    last_sequence: BTreeMap<SourceId, u64>,
    // Include the producer and relation target in the key. One parent may
    // have multiple children and each edge must retain independent TTL and
    // provenance; the former (entity, descriptor) key overwrote siblings.
    facts: BTreeMap<(SourceId, EntityId, DescriptorId, u64), MachineFact>,
    entities: BTreeMap<EntityId, EntitySummary>,
    services: BTreeMap<EntityId, ServiceIdentitySummary>,
    research: VecDeque<ResearchInsight>,
    relations: VecDeque<RelationSummary>,
    episodes: VecDeque<EpisodeSummary>,
    changes: VecDeque<ChangeSummary>,
    last_workload: Option<WorkloadClass>,
    next_episode: u64,
    self_model: SelfModelSnapshot,
    /// The completed cycle cost arrives AFTER its world snapshot was
    /// published. Never attribute it to a later world tick by accident.
    own_cycle_sampled_world_ns: Option<u64>,
    own_resources_sampled_world_ns: Option<u64>,
    forecasts: ForecastBook,
    investigations: InvestigationBook,
    technical_tasks: TechnicalTaskBook,
    joint_resources: JointResourceBook,
    /// Original physical cut at a change of the thermal authority regime.
    /// A cached Source1/6 acquisition predating that cut is not reclassified
    /// by arriving later in the current owner tick.
    thermal_scope_started_ns: Option<u64>,
    /// Last clock at which every live fact was checked against its TTL.
    /// A subsequent ingestion at the SAME clock cannot introduce an already
    /// expired fact: validate_ingress rejects expires<=now.
    last_retirement_pass_ns: u64,
    optional_allowed: bool,
    published: Arc<MachineUnderstandingSnapshot>,
}

fn fact_storage_key(fact: &MachineFact) -> (SourceId, EntityId, DescriptorId, u64) {
    let target = match &fact.value {
        Some(FactValue::Relation { target, .. }) => target.0,
        _ => 0,
    };
    (fact.source, fact.entity, fact.descriptor, target)
}

impl MachineUnderstandingRuntime {
    pub fn new(identity: UnderstandingIdentity, origin: UnderstandingOrigin) -> Self {
        let descriptors = builtin_descriptors()
            .into_iter()
            .map(|descriptor| (descriptor.id, descriptor))
            .collect::<BTreeMap<_, _>>();
        debug_assert!(descriptors.len() <= MAX_DESCRIPTORS);
        let snapshot = blank_snapshot(identity);
        Self {
            origin,
            identity,
            descriptors,
            producers: BTreeMap::new(),
            source_status: BTreeMap::new(),
            source_expected: BTreeMap::new(),
            last_sequence: BTreeMap::new(),
            facts: BTreeMap::new(),
            entities: BTreeMap::new(),
            services: BTreeMap::new(),
            research: VecDeque::new(),
            relations: VecDeque::new(),
            episodes: VecDeque::new(),
            changes: VecDeque::new(),
            last_workload: None,
            next_episode: 1,
            self_model: snapshot.self_model,
            own_cycle_sampled_world_ns: None,
            own_resources_sampled_world_ns: None,
            forecasts: ForecastBook::default(),
            investigations: InvestigationBook::default(),
            technical_tasks: TechnicalTaskBook::default(),
            joint_resources: JointResourceBook::default(),
            thermal_scope_started_ns: None,
            last_retirement_pass_ns: 0,
            optional_allowed: false,
            published: Arc::new(snapshot),
        }
    }

    pub fn origin(&self) -> UnderstandingOrigin {
        self.origin
    }

    pub fn descriptor(&self, id: DescriptorId) -> Option<&FactDescriptor> {
        self.descriptors.get(&id)
    }

    /// Existing read-only Source5 Arc is required even when a failed or
    /// genuinely empty launchd scan has no Direct service facts to publish.
    fn authenticates_technical_scan(
        &self,
        permit: &ProducerPermit,
        origin: UnderstandingIdentity,
    ) -> bool {
        let owner = &permit.0;
        self.optional_allowed
            && !self.identity.world.kill_switch
            && !self.identity.world.sleeping
            && owner.source == SourceId(5)
            && owner.direct
            && owner.descriptors.contains(&DESC_LAUNCHD_RUNNING)
            && owner.daemon_epoch == self.identity.world.daemon_epoch
            && owner.consent_revision == self.identity.consent_revision
            && owner.capability_revision == self.identity.world.capability_revision
            && owner.session_revision == self.identity.world.session_revision
            && owner.topology_revision == self.identity.topology_revision
            && self
                .producers
                .get(&SourceId(5))
                .is_some_and(|registered| Arc::ptr_eq(registered, &permit.0))
            && origin.shares_live_scope(&self.identity)
            && origin.world.workload_id == self.identity.world.workload_id
    }

    /// The worker event supplies a verified actual dequeue clock. The owner
    /// issues any prediction at real receipt, never at the enqueue timestamp.
    pub fn begin_technical_scan(
        &mut self,
        permit: &ProducerPermit,
        origin: UnderstandingIdentity,
        sequence: u64,
        worker_began_ns: u64,
        owner_issued_ns: u64,
    ) -> bool {
        if !self.authenticates_technical_scan(permit, origin)
            || owner_issued_ns < worker_began_ns
            || owner_issued_ns.saturating_sub(worker_began_ns) > TECHNICAL_TASK_TTL_NS
        {
            return false;
        }
        self.technical_tasks.begin(
            permit,
            origin,
            self.last_workload.unwrap_or(WorkloadClass::Unknown),
            sequence,
            worker_began_ns,
            owner_issued_ns,
            permit.0.generation,
        )
    }

    pub fn finish_technical_scan(
        &mut self,
        permit: &ProducerPermit,
        origin: UnderstandingIdentity,
        sequence: u64,
        worker_ended_ns: u64,
        owner_received_ns: u64,
        failed: bool,
    ) -> bool {
        if !self.authenticates_technical_scan(permit, origin) || worker_ended_ns > owner_received_ns
        {
            return false;
        }
        self.technical_tasks.finish(
            permit,
            origin,
            self.last_workload.unwrap_or(WorkloadClass::Unknown),
            sequence,
            worker_ended_ns,
            owner_received_ns,
            failed,
        )
    }

    /// Called exclusively on the single writer's existing worker-event
    /// drain. It is a coverage warning, never a job or Direct observation.
    /// Even one missing BEGIN/TERMINAL invalidates all current prospective
    /// technical cohort scores until a newly scoped producer is established.
    pub fn report_technical_event_delivery_loss(&mut self, missed: u64) {
        self.technical_tasks.mark_event_delivery_loss(missed);
    }

    /// A producer being live is not proof that a particular series still has
    /// a direct observation. The same key may now contain an Unavailable or
    /// Derived placeholder; neither can authorize a forecast admission.
    fn has_live_direct_series(
        &self,
        source: SourceId,
        generation: u64,
        entity: EntityId,
        descriptor: DescriptorId,
        now_ns: u64,
    ) -> bool {
        now_ns > 0
            && self
                .facts
                .range((source, entity, descriptor, 0)..=(source, entity, descriptor, u64::MAX))
                .any(|(_, fact)| {
                    fact.source_generation == generation
                        && fact.value.is_some()
                        && fact.quality == ObservationQuality::Direct
                        && fact.observed_host_ns > 0
                        && fact.observed_host_ns <= now_ns
                        && fact.expires_host_ns > now_ns
                        && fact.identity.shares_live_scope(&self.identity)
                })
    }

    /// Representation admission must be strictly narrower than ordinary
    /// source liveness: a research transfer may legitimately WAIT for a new
    /// workload while its previous producer remains alive, but no Core owner
    /// receipt may borrow that old workload's Direct witness.
    fn has_current_workload_direct_series(
        &self,
        source: SourceId,
        generation: u64,
        entity: EntityId,
        descriptor: DescriptorId,
        now_ns: u64,
    ) -> bool {
        self.has_live_direct_series(source, generation, entity, descriptor, now_ns)
            && self
                .facts
                .range((source, entity, descriptor, 0)..=(source, entity, descriptor, u64::MAX))
                .any(|(_, fact)| {
                    fact.source_generation == generation
                        && fact.quality == ObservationQuality::Direct
                        && fact.value.is_some()
                        && fact.observed_host_ns <= now_ns
                        && fact.expires_host_ns > now_ns
                        && fact.identity.shares_live_scope(&self.identity)
                        && fact.identity.world.workload_id == self.identity.world.workload_id
                        && fact.identity.world.thermal_revision
                            == self.identity.world.thermal_revision
                        && self
                            .episodes
                            .back()
                            .is_some_and(|episode| fact.observed_host_ns >= episode.began_ns)
                })
    }

    /// Only proposals supported by an authenticated currently registered
    /// direct producer may reach the independent generation owner. Unverified
    /// source identifiers in old snapshots have no admission path.
    pub fn ready_observational_proposals(&self, now_ns: u64) -> Vec<ObservationAdmissionProposal> {
        if !self.optional_allowed || now_ns == 0 {
            return Vec::new();
        }
        self.forecasts
            .ready_proposals(self.identity, now_ns)
            .into_iter()
            .filter_map(|mut proposal| {
                let producer = self.producers.get(&proposal.source).filter(|producer| {
                    producer.direct
                        && producer.generation == proposal.source_generation
                        && producer.daemon_epoch == proposal.identity.world.daemon_epoch
                        && producer
                            .descriptors
                            .contains(&proposal.candidate.descriptor)
                })?;
                let valid = matches!(
                    self.source_status.get(&proposal.source),
                    Some(SourceStatus::Verified | SourceStatus::Partial)
                ) && self
                    .descriptors
                    .get(&proposal.candidate.descriptor)
                    .is_some_and(|descriptor| descriptor.unit == proposal.unit)
                    && self.has_current_workload_direct_series(
                        proposal.source,
                        proposal.source_generation,
                        proposal.entity,
                        proposal.candidate.descriptor,
                        now_ns,
                    );
                if valid {
                    proposal.witness = Some(ProducerPermit(Arc::clone(producer)));
                    Some(proposal)
                } else {
                    None
                }
            })
            .collect()
    }

    /// Accept only a nonserializable, already issued GenerationStore receipt.
    /// It is consumed by value, is scoped to the current RSI parent and cannot
    /// activate a different live producer or a post-restart observational epoch.
    pub fn apply_observational_receipt(
        &mut self,
        receipt: UnderstandingAdmissionReceipt,
        active_rsi: GenerationId,
        now_ns: u64,
    ) -> bool {
        if !self.optional_allowed
            || receipt.owner_generation != active_rsi
            || receipt.issued_ns == 0
            || receipt.issued_ns > now_ns
            || receipt.expires_ns <= now_ns
            || !receipt.identity.shares_live_scope(&self.identity)
            || receipt.identity.world.workload_id != self.identity.world.workload_id
            || receipt.identity.world.thermal_revision != self.identity.world.thermal_revision
        {
            return false;
        }
        let Some(producer) = self.producers.get(&receipt.source) else {
            return false;
        };
        if !producer.direct
            || producer.generation != receipt.source_generation
            || !producer.descriptors.contains(&receipt.descriptor)
            || !matches!(
                self.source_status.get(&receipt.source),
                Some(SourceStatus::Verified | SourceStatus::Partial)
            )
            || !self.has_current_workload_direct_series(
                receipt.source,
                receipt.source_generation,
                receipt.entity,
                receipt.descriptor,
                now_ns,
            )
        {
            return false;
        }
        self.forecasts
            .apply_owner_receipt(&receipt, self.identity, now_ns)
    }

    /// RSI mutation/rollback and process-owner changes are higher authority
    /// than any observational inference. No persisted candidate is restored
    /// as active after daemon restart.
    pub fn reconcile_observational_owner(&mut self, active_rsi: GenerationId) -> bool {
        self.forecasts.reconcile_owner(active_rsi.0)
    }

    /// Only the trusted daemon's adapter initialization should call this API.
    /// The returned handle stays inside the process; no JSON/IPC encoding exists.
    pub fn authorize_source(
        &mut self,
        source: SourceId,
        generation: u64,
        consent_revision: u64,
        descriptors: &[DescriptorId],
        direct: bool,
    ) -> Result<ProducerPermit, &'static str> {
        if source.0 == 0
            || generation == 0
            || consent_revision != self.identity.consent_revision
            || descriptors.is_empty()
            || descriptors.len() > 16
            || descriptors
                .iter()
                .any(|id| !self.descriptors.contains_key(id))
        {
            return Err("invalid producer declaration");
        }
        let allowed = descriptors.iter().copied().collect::<BTreeSet<_>>();
        if allowed.len() != descriptors.len()
            || self.producers.len() >= 32 && !self.producers.contains_key(&source)
        {
            return Err("duplicate or over-capacity producer declaration");
        }
        // Re-registration replaces the only authenticated producer handle.
        // Any inference admitted under its former generation is withdrawn
        // BEFORE the new source can contribute facts, even if the PID or
        // numeric SourceId happens to be reused.
        if let Some(previous) = self.producers.get(&source) {
            self.forecasts.retire_source(source, previous.generation);
        }
        if source == SourceId(5) {
            self.technical_tasks.reset_new_producer();
        }
        if source == SourceId(1) || source == SourceId(6) {
            self.joint_resources.reset_new_source();
        }
        let registration = Arc::new(ProducerRegistration {
            source,
            generation,
            daemon_epoch: self.identity.world.daemon_epoch,
            consent_revision,
            capability_revision: self.identity.world.capability_revision,
            session_revision: self.identity.world.session_revision,
            topology_revision: self.identity.topology_revision,
            descriptors: allowed,
            direct,
        });
        self.producers.insert(source, Arc::clone(&registration));
        self.source_status
            .insert(source, SourceStatus::ProducerSilent);
        self.source_expected.remove(&source);
        self.last_sequence.remove(&source);
        // Previously-issued source handles can no longer admit facts.
        self.facts.retain(|_, f| f.source != source);
        self.relations.retain(|r| r.source != source);
        self.services.retain(|_, service| service.source != source);
        self.research.retain(|insight| insight.source != source);
        if self
            .investigations
            .active_series()
            .is_some_and(|(s, _, _, _)| s == source)
        {
            let was_active = self.investigations.active();
            let was_transfer = self.investigations.validation_pending();
            self.investigations.cancel(self.published.watermark_ns);
            self.note_investigation_transition(was_active, was_transfer);
        }
        // This new Arc registration supersedes any prior same-numbered
        // generation. Do not re-evaluate historical receipts as a live cohort.
        self.investigations.invalidate_portfolio_for_source(source);
        self.reconstruct_entities();
        Ok(ProducerPermit(registration))
    }

    pub fn revoke_source(&mut self, source: SourceId) {
        if source == SourceId(1) || source == SourceId(6) {
            self.joint_resources
                .retire(JointResourceCensor::SourceChanged);
        }
        if source == SourceId(5) {
            self.technical_tasks.reset_new_producer();
        }
        if let Some(old) = self.producers.remove(&source) {
            self.forecasts.retire_source(source, old.generation);
        }
        let revoked: Vec<_> = self
            .facts
            .values()
            .filter(|fact| fact.source == source)
            .cloned()
            .collect();
        for fact in &revoked {
            self.record_change(
                fact,
                ChangeKind::Revoked,
                fact.value.clone(),
                None,
                self.published.watermark_ns,
            );
        }
        self.facts.retain(|_, fact| fact.source != source);
        self.relations.retain(|r| r.source != source);
        self.services.retain(|_, service| service.source != source);
        self.research.retain(|insight| insight.source != source);
        if self
            .investigations
            .active_series()
            .is_some_and(|(s, _, _, _)| s == source)
        {
            let was_active = self.investigations.active();
            let was_transfer = self.investigations.validation_pending();
            self.investigations.cancel(self.published.watermark_ns);
            self.note_investigation_transition(was_active, was_transfer);
        }
        self.investigations.invalidate_portfolio_for_source(source);
        self.source_status
            .insert(source, SourceStatus::PermissionDenied);
        self.source_expected.remove(&source);
        self.last_sequence.remove(&source);
        self.reconstruct_entities();
    }

    /// A real producer census confirmed exit or PID birth replacement. It
    /// invalidates this live process immediately, with no actuator action.
    pub fn invalidate_entity(&mut self, source: SourceId, entity: EntityId, now_ns: u64) {
        if source == SourceId(1) {
            self.joint_resources.retire_if_process(entity);
        }
        let invalidated: Vec<_> = self
            .facts
            .values()
            .filter(|fact| {
                (fact.source == source && fact.entity == entity)
                    || matches!(&fact.value, Some(FactValue::Relation { target, .. }) if *target == entity)
            })
            .cloned()
            .collect();
        for fact in &invalidated {
            self.record_change(
                fact,
                ChangeKind::Invalidated,
                fact.value.clone(),
                None,
                now_ns,
            );
        }
        self.facts.retain(|_, fact| {
            let is_target_fact = fact.source == source && fact.entity == entity;
            let references_target = matches!(&fact.value, Some(FactValue::Relation { target, .. }) if *target == entity);
            !(is_target_fact || references_target)
        });
        self.relations
            .retain(|edge| edge.from != entity && edge.to != entity);
        self.services.remove(&entity);
        self.research.retain(|insight| insight.entity != entity);
        self.forecasts.retire_entity(entity);
        if self
            .investigations
            .active_series()
            .is_some_and(|(_, _, active_entity, _)| active_entity == entity)
        {
            let was_active = self.investigations.active();
            let was_transfer = self.investigations.validation_pending();
            self.investigations.cancel(now_ns);
            self.note_investigation_transition(was_active, was_transfer);
        }
        self.investigations
            .invalidate_portfolio_for_entity(source, entity);
        self.reconstruct_entities();
    }

    /// Explicitly mark inventory surfaces for which the daemon has no real
    /// enumerator. Never infer healthy coverage from a declared enum.
    pub fn mark_unavailable_source(&mut self, source: SourceId, status: SourceStatus) {
        if matches!(
            status,
            SourceStatus::Unsupported
                | SourceStatus::Disabled
                | SourceStatus::PermissionDenied
                | SourceStatus::ProducerSilent
        ) {
            if matches!(
                status,
                SourceStatus::Unsupported | SourceStatus::Disabled | SourceStatus::PermissionDenied
            ) {
                // Hard denial retires live facts, exact source forecasts and
                // the old unforgeable permit. A mere grade change would let
                // stale evidence remain queryable and the same permit mint
                // fresh Direct on its next sample. Recovery must call
                // authorize_source, which creates a NEW Arc registration.
                self.revoke_source(source);
            }
            self.source_status.insert(source, status);
            self.research.retain(|insight| insight.source != source);
            if self
                .investigations
                .active_series()
                .is_some_and(|(active_source, _, _, _)| active_source == source)
            {
                let was_active = self.investigations.active();
                let was_transfer = self.investigations.validation_pending();
                self.investigations.cancel(self.published.watermark_ns);
                self.note_investigation_transition(was_active, was_transfer);
            }
        }
    }

    /// A previously working technical producer failed to sample. Withdraw
    /// its live claims immediately rather than presenting stale "running"
    /// services as verified for the remainder of their TTL. Registration
    /// remains intact so a later good sample can recover with the same permit.
    pub fn mark_producer_silent(&mut self, source: SourceId, now_ns: u64) {
        if source == SourceId(1) || source == SourceId(6) {
            self.joint_resources
                .retire(JointResourceCensor::SourceChanged);
        }
        let removed: Vec<_> = self
            .facts
            .values()
            .filter(|fact| fact.source == source)
            .cloned()
            .collect();
        for fact in &removed {
            self.record_change(
                fact,
                ChangeKind::Invalidated,
                fact.value.clone(),
                None,
                now_ns,
            );
        }
        self.facts.retain(|_, fact| fact.source != source);
        self.services.retain(|_, service| service.source != source);
        self.research.retain(|insight| insight.source != source);
        self.relations.retain(|relation| relation.source != source);
        if let Some(producer) = self.producers.get(&source) {
            self.forecasts.retire_source(source, producer.generation);
        }
        if self
            .investigations
            .active_series()
            .is_some_and(|(active_source, _, _, _)| active_source == source)
        {
            let was_active = self.investigations.active();
            let was_transfer = self.investigations.validation_pending();
            self.investigations.cancel(now_ns);
            self.note_investigation_transition(was_active, was_transfer);
        }
        // A failed producer has no current census either. In particular,
        // launchd's old 35s expected/observed counts must not outlive a
        // confirmed failure as if a new inventory had been sampled.
        self.source_expected.remove(&source);
        self.reconstruct_entities();
        self.mark_unavailable_source(source, SourceStatus::ProducerSilent);
    }

    /// A correct sample from a single launchd bootstrap namespace remains
    /// Partial even if every line in that namespace was ingested. A census
    /// request/queued job without a live Direct fact is NOT proof of an
    /// admitted service: only a verified producer with at least one exact
    /// live, non-null Direct fact may acquire this source-grade.
    pub fn mark_partial_source(&mut self, source: SourceId, now_ns: u64) {
        let Some(producer) = self.producers.get(&source) else {
            return;
        };
        if now_ns == 0
            || !producer.direct
            || !matches!(
                self.source_status.get(&source),
                Some(SourceStatus::Verified | SourceStatus::Partial)
            )
        {
            return;
        }
        let direct_live = self
            .facts
            .range(
                (source, EntityId(0), DescriptorId(0), 0)
                    ..=(source, EntityId(u64::MAX), DescriptorId(u16::MAX), u64::MAX),
            )
            .any(|(_, fact)| {
                fact.source_generation == producer.generation
                    && fact.quality == ObservationQuality::Direct
                    && fact.value.is_some()
                    && fact.observed_host_ns > 0
                    && fact.observed_host_ns <= now_ns
                    && fact.expires_host_ns > now_ns
                    && fact.identity.shares_live_scope(&self.identity)
            });
        if direct_live {
            self.source_status.insert(source, SourceStatus::Partial);
        }
    }

    pub fn annotate_service(
        &mut self,
        source: SourceId,
        entity: EntityId,
        label: String,
        now_ns: u64,
    ) -> bool {
        if label.is_empty()
            || label.len() > 96
            || !label
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
        {
            return false;
        }
        let Some(fact) = self.facts.values().find(|fact| {
            fact.source == source
                && fact.entity == entity
                && fact.entity_kind == EntityKind::ServiceProcess
                && fact.descriptor == DESC_LAUNCHD_RUNNING
                && fact.quality == ObservationQuality::Direct
                && fact.observed_host_ns <= now_ns
                && fact.expires_host_ns > now_ns
        }) else {
            return false;
        };
        if !self.services.contains_key(&entity) && self.services.len() >= 32 {
            return false;
        }
        self.services.insert(
            entity,
            ServiceIdentitySummary {
                entity,
                label,
                source,
                source_generation: fact.source_generation,
                observed_ns: fact.observed_host_ns,
                expires_ns: fact.expires_host_ns,
            },
        );
        true
    }

    /// Denominator comes from a successful real collector refresh. A rotating
    /// sample of a 500-process table must never claim complete coverage.
    pub fn set_source_census(&mut self, source: SourceId, expected: u32, now_ns: u64) {
        if self.producers.contains_key(&source) && now_ns > 0 {
            self.source_expected.insert(source, (expected, now_ns));
        }
    }

    pub fn has_live_entity(&self, id: EntityId) -> bool {
        self.entities.contains_key(&id)
    }

    pub fn is_current_direct_producer(
        &self,
        source: SourceId,
        generation: u64,
        descriptors: &[DescriptorId],
    ) -> bool {
        self.producers.get(&source).is_some_and(|producer| {
            producer.direct
                && producer.generation == generation
                && descriptors
                    .iter()
                    .all(|descriptor| producer.descriptors.contains(descriptor))
                && matches!(
                    self.source_status.get(&source),
                    Some(SourceStatus::Verified | SourceStatus::Partial)
                )
        })
    }

    /// Admit a utility result ONLY into a diagnostic shadow record, provided
    /// its input is still a current real fact from the same authenticated
    /// producer and time window. No registry, action or forecast authority is
    /// created by this operation.
    pub fn record_research_completion(
        &mut self,
        completion: ResearchCompletion,
        now_ns: u64,
    ) -> bool {
        if !self.optional_allowed
            || completion.terminal != ResearchTerminal::Completed
            || !completion.identity.shares_live_scope(&self.identity)
            || completion.identity.world.workload_id != self.identity.world.workload_id
            || completion.issued_ns == 0
            || completion.issued_ns > now_ns
            || now_ns.saturating_sub(completion.issued_ns) > 5_000_000_000
            || completion.manifest.source != completion.source
            || completion.manifest.inputs.len() != 1
            || completion.elapsed_us > u64::from(completion.manifest.budget_us)
            || !self.is_current_direct_producer(
                completion.source,
                completion.source_generation,
                &completion.manifest.inputs,
            )
        {
            return false;
        }
        let unit = match completion.manifest.validate(|descriptor| {
            self.descriptors
                .get(&descriptor)
                .map(|descriptor| descriptor.unit)
        }) {
            Ok(unit) => unit,
            Err(_) => return false,
        };
        let Some(value) = completion.result.filter(|result| {
            result.unit == unit
                && result.value.is_finite()
                && (unit != Unit::Boolean || result.value == 0.0 || result.value == 1.0)
        }) else {
            return false;
        };
        let linked = self.facts.values().any(|fact| {
            fact.source == completion.source
                && fact.source_generation == completion.source_generation
                && fact.sequence == completion.source_sequence
                && fact.id == completion.source_fact
                && fact.entity == completion.entity
                && fact.descriptor == completion.manifest.inputs[0]
                && fact.quality == ObservationQuality::Direct
                && fact.identity.world.workload_id == self.identity.world.workload_id
                && fact.value.is_some()
                && fact.observed_host_ns <= completion.issued_ns
                && fact.expires_host_ns > now_ns
        });
        if !linked {
            return false;
        }
        if self.research.len() >= 16 {
            self.research.pop_front();
        }
        self.research.push_back(ResearchInsight {
            research_id: completion.id,
            entity: completion.entity,
            source_fact: completion.source_fact,
            source: completion.source,
            source_generation: completion.source_generation,
            source_sequence: completion.source_sequence,
            manifest: completion.manifest,
            unit,
            value: value.value,
            knowledge: KnowledgeClass::Simulated,
            quality: ObservationQuality::Derived,
            evaluated_us: completion.elapsed_us,
            observed_ns: now_ns,
            expires_ns: now_ns.saturating_add(5_000_000_000),
            admitted: false,
            causal_verified: false,
        });
        true
    }

    /// Propose one genuine prospective *observational* study from a
    /// previously scored underperforming exact technical series. This uses
    /// the current owner Direct fact and NEVER creates a predictor/RSI grant.
    /// Called only from the existing optional-safe daemon research cadence.
    pub fn investigate_underperforming_forecast(&mut self, now_ns: u64) -> bool {
        if !self.optional_allowed || now_ns == 0 || self.investigations.active() {
            return false;
        }
        let workload = self
            .episodes
            .back()
            .map_or(WorkloadClass::Unknown, |e| e.workload);
        for (source, generation, entity, descriptor) in self.forecasts.underperforming_series() {
            if !matches!(
                self.source_status.get(&source),
                Some(SourceStatus::Verified | SourceStatus::Partial)
            ) || !self
                .has_current_workload_direct_series(source, generation, entity, descriptor, now_ns)
            {
                continue;
            }
            let Some(fact) = self.facts.values().find(|fact| {
                (
                    fact.source,
                    fact.source_generation,
                    fact.entity,
                    fact.descriptor,
                ) == (source, generation, entity, descriptor)
                    && fact.quality == ObservationQuality::Direct
                    && fact.value.is_some()
                    && fact.expires_host_ns > now_ns
                    && fact.observed_host_ns <= now_ns
                    && fact.identity.world.workload_id == self.identity.world.workload_id
                    && self
                        .episodes
                        .back()
                        .is_some_and(|episode| fact.observed_host_ns >= episode.began_ns)
            }) else {
                continue;
            };
            let Some(shape) = self.descriptors.get(&descriptor) else {
                continue;
            };
            if self.investigations.propose(
                fact,
                self.identity,
                workload,
                shape.unit,
                (shape.minimum, shape.maximum),
                now_ns,
            ) {
                self.self_model.research_investigations_started = self
                    .self_model
                    .research_investigations_started
                    .saturating_add(1);
                return true;
            }
        }
        false
    }

    pub fn record_own_cycle_us(&mut self, micros: u64, sampled_world_ns: u64) {
        self.self_model.own_cycle_us = (sampled_world_ns > 0).then_some(micros);
        self.own_cycle_sampled_world_ns = (sampled_world_ns > 0).then_some(sampled_world_ns);
    }

    /// One owner records a single state change after research ingestion,
    /// revocation or expiry. This is diagnostic accounting, NOT DecisionId.
    fn note_investigation_transition(&mut self, before_exploration: bool, before_transfer: bool) {
        if before_exploration && !self.investigations.active() {
            self.self_model.research_investigations_terminal = self
                .self_model
                .research_investigations_terminal
                .saturating_add(1);
        }
        if before_transfer && !self.investigations.validation_pending() {
            self.self_model.research_transfer_terminal =
                self.self_model.research_transfer_terminal.saturating_add(1);
            match self.investigations.last_transfer_verdict() {
                Some(TransferVerdict::Supported) => {
                    self.self_model.research_transfer_supported = self
                        .self_model
                        .research_transfer_supported
                        .saturating_add(1);
                }
                Some(TransferVerdict::Rejected) => {
                    self.self_model.research_transfer_rejected =
                        self.self_model.research_transfer_rejected.saturating_add(1);
                }
                _ => {}
            }
        }
    }

    pub fn record_own_resources(
        &mut self,
        rss_bytes: Option<u64>,
        cpu_percent: Option<f32>,
        sampled_world_ns: u64,
    ) {
        self.self_model.own_rss_bytes = rss_bytes;
        self.self_model.own_cpu_percent = cpu_percent.filter(|cpu| cpu.is_finite() && *cpu >= 0.0);
        self.own_resources_sampled_world_ns = (sampled_world_ns > 0
            && (self.self_model.own_rss_bytes.is_some()
                || self.self_model.own_cpu_percent.is_some()))
        .then_some(sampled_world_ns);
    }

    pub fn pending_joint_sample(&self) -> Option<JointResourceSampleWindow> {
        self.optional_allowed
            .then(|| self.joint_resources.pending_sample())
            .flatten()
    }

    /// Physical Source6 pressure remains the SAME previously ingested Direct
    /// fact after a failed native RSS attempt. A second owner tick may retry
    /// the reserved RSS within 500ms without manufacturing a new pressure
    /// generation or stamping the cached VM sample as newly acquired.
    /// Final joint admission still checks both original facts and PID+birth.
    pub fn has_eligible_reserved_joint_pressure(&self, now_ns: u64) -> bool {
        self.eligible_reserved_joint_pressure_age_ns(now_ns)
            .is_some()
    }

    /// The acquisition age comes from the original authenticated Source6
    /// fact. Swap-only cache turnover is not evidence that this still-live
    /// physical VM fact disappeared, nor is it a fresh acquisition.
    pub fn eligible_reserved_joint_pressure_age_ns(&self, now_ns: u64) -> Option<u64> {
        let window = self
            .pending_joint_sample()
            .filter(|window| window.contains(now_ns))?;
        let producer = self.producers.get(&SourceId(6))?;
        let fact = self
            .facts
            .get(&(SourceId(6), EntityId(1), DESC_PRESSURE, 0))?;
        (producer.direct
            && producer.daemon_epoch == self.identity.world.daemon_epoch
            && producer.consent_revision == self.identity.consent_revision
            && producer.capability_revision == self.identity.world.capability_revision
            && producer.session_revision == self.identity.world.session_revision
            && producer.topology_revision == self.identity.topology_revision
            && producer.descriptors.contains(&DESC_PRESSURE)
            && matches!(
                self.source_status.get(&SourceId(6)),
                Some(SourceStatus::Verified | SourceStatus::Partial)
            )
            && fact.source_generation == producer.generation
            && fact.sequence > 0
            && fact.quality == ObservationQuality::Direct
            && fact.entity_kind == EntityKind::Host
            && fact.identity.shares_live_scope(&self.identity)
            && fact.identity.world.workload_id == self.identity.world.workload_id
            && fact.identity.world.thermal_revision == self.identity.world.thermal_revision
            // A VM sample physically acquired before the current workload
            // episode is not the prospective pressure label of this phase,
            // even when the outer WorldIdentity workload_id stayed fixed.
            && self.episodes.back().is_some_and(|episode| {
                episode.workload == self.last_workload.unwrap_or(WorkloadClass::Unknown)
                    && fact.observed_host_ns >= episode.began_ns
            })
            && fact.observed_host_ns > 0
            && fact.observed_host_ns <= now_ns
            && now_ns - fact.observed_host_ns <= 500_000_000
            && fact.expires_host_ns > now_ns
            && window.contains(fact.observed_host_ns)
            && matches!(&fact.value, Some(FactValue::Scalar { value }) if value.is_finite() && (0.0..=1.0).contains(value)))
            .then_some(now_ns.saturating_sub(fact.observed_host_ns))
    }

    /// Owner-only technical pair from TWO already-ingested and currently
    /// authorized Direct receipts. RSS uses this tick; the independent VM
    /// acquisition must be no older than 500ms. A caller cannot
    /// provide RSS, pressure, source credentials or a manufactured TaskId.
    /// A missing member remains Unknown; never zero-filled or treated as a
    /// successful future prediction.
    pub fn observe_joint_resources(&mut self, process: EntityId, now_ns: u64) -> bool {
        if !self.optional_allowed
            || now_ns == 0
            || self.identity.world.kill_switch
            || self.identity.world.sleeping
        {
            return false;
        }
        let authorized = |source: SourceId, descriptor: DescriptorId| {
            self.producers.get(&source).filter(|producer| {
                producer.direct
                    && producer.daemon_epoch == self.identity.world.daemon_epoch
                    && producer.consent_revision == self.identity.consent_revision
                    && producer.capability_revision == self.identity.world.capability_revision
                    && producer.session_revision == self.identity.world.session_revision
                    && producer.topology_revision == self.identity.topology_revision
                    && producer.descriptors.contains(&descriptor)
                    && matches!(
                        self.source_status.get(&source),
                        Some(SourceStatus::Verified | SourceStatus::Partial)
                    )
            })
        };
        let Some(memory_owner) = authorized(SourceId(1), DESC_PROCESS_MEMORY) else {
            return false;
        };
        let Some(pressure_owner) = authorized(SourceId(6), DESC_PRESSURE) else {
            return false;
        };
        let Some(rss) = self
            .facts
            .get(&(SourceId(1), process, DESC_PROCESS_MEMORY, 0))
        else {
            return false;
        };
        let Some(pressure) = self
            .facts
            .get(&(SourceId(6), EntityId(1), DESC_PRESSURE, 0))
        else {
            return false;
        };
        let live = |fact: &MachineFact, generation: u64| {
            fact.source_generation == generation
                && fact.quality == ObservationQuality::Direct
                && fact.sequence > 0
                && fact.observed_host_ns <= now_ns
                && fact.expires_host_ns > now_ns
                && fact.identity.shares_live_scope(&self.identity)
                && fact.identity.world.workload_id == self.identity.world.workload_id
        };
        if !live(rss, memory_owner.generation)
            || !live(pressure, pressure_owner.generation)
            || !self.episodes.back().is_some_and(|episode| {
                episode.workload == self.last_workload.unwrap_or(WorkloadClass::Unknown)
                    && pressure.observed_host_ns >= episode.began_ns
                    && rss.observed_host_ns >= episode.began_ns
            })
            || rss.observed_host_ns != now_ns
            || now_ns.saturating_sub(pressure.observed_host_ns) > 500_000_000
            || self
                .joint_resources
                .pending_sample()
                .is_some_and(|window| !window.contains(pressure.observed_host_ns))
            || rss.entity_kind != EntityKind::ProcessInstance
            || pressure.entity_kind != EntityKind::Host
        {
            return false;
        }
        let (Some(FactValue::Count { value: bytes }), Some(FactValue::Scalar { value: load })) =
            (&rss.value, &pressure.value)
        else {
            return false;
        };
        if *bytes > (1_u64 << 53) || !load.is_finite() || !(0.0..=1.0).contains(load) {
            return false;
        }
        self.joint_resources.observe(JointResourcePair {
            identity: self.identity,
            workload: self.last_workload.unwrap_or(WorkloadClass::Unknown),
            process,
            process_generation: memory_owner.generation,
            pressure_generation: pressure_owner.generation,
            process_sequence: rss.sequence,
            pressure_sequence: pressure.sequence,
            observed_ns: now_ns,
            rss_bytes: *bytes,
            pressure: *load,
        })
    }

    /// No rejection consumes sequence or updates its baseline.
    pub fn ingest(
        &mut self,
        permit: &ProducerPermit,
        fact: MachineFact,
        now_host_ns: u64,
    ) -> IngestDisposition {
        let result = self.validate_ingress(permit, &fact, now_host_ns);
        if result != IngestDisposition::Inserted {
            self.self_model.rejects = self.self_model.rejects.saturating_add(1);
            return result;
        }
        let key = fact_storage_key(&fact);
        if !self.facts.contains_key(&key) && self.facts.len() >= MAX_FACTS {
            self.self_model.rejects = self.self_model.rejects.saturating_add(1);
            return IngestDisposition::CapacityRejected;
        }
        if !self.entities.contains_key(&fact.entity) && self.entities.len() >= MAX_NODES {
            self.self_model.rejects = self.self_model.rejects.saturating_add(1);
            return IngestDisposition::CapacityRejected;
        }
        if let Some(FactValue::Relation { target, relation }) = fact.value.as_ref() {
            let existing = self.relations.iter().any(|edge| {
                edge.source == fact.source
                    && edge.from == fact.entity
                    && edge.to == *target
                    && edge.kind == *relation
            });
            if !existing
                && (self.relations.len() >= MAX_RELATIONS
                    || self
                        .relations
                        .iter()
                        .filter(|edge| edge.from == fact.entity)
                        .count()
                        >= 16)
            {
                self.self_model.rejects = self.self_model.rejects.saturating_add(1);
                return IngestDisposition::CapacityRejected;
            }
        }

        let previous = self.facts.get(&key).map(|before| before.value.clone());
        let existed = previous.is_some();
        if previous.as_ref() != Some(&fact.value) {
            let kind = if existed {
                ChangeKind::Updated
            } else {
                ChangeKind::Introduced
            };
            self.record_change(
                &fact,
                kind,
                previous.flatten(),
                fact.value.clone(),
                now_host_ns,
            );
        }
        self.last_sequence.insert(fact.source, fact.sequence);
        self.source_status.insert(
            fact.source,
            if fact.quality == ObservationQuality::Direct {
                SourceStatus::Verified
            } else {
                SourceStatus::Stale
            },
        );
        if fact.value.is_some() && fact.quality != ObservationQuality::Unavailable {
            self.entities
                .entry(fact.entity)
                .and_modify(|entity| {
                    entity.last_observed_ns = fact.observed_host_ns;
                    entity.fresh = true;
                })
                .or_insert(EntitySummary {
                    id: fact.entity,
                    kind: fact.entity_kind,
                    last_observed_ns: fact.observed_host_ns,
                    fresh: true,
                });
        }

        if let Some(FactValue::Relation { target, relation }) = fact.value.as_ref() {
            // Parentage is verified only because the target is a live instance
            // that was independently observed in this runtime.
            if let Some(old) = self.relations.iter_mut().find(|r| {
                r.source == fact.source
                    && r.from == fact.entity
                    && r.to == *target
                    && r.kind == *relation
            }) {
                old.expires_host_ns = fact.expires_host_ns;
            } else {
                self.relations.push_back(RelationSummary {
                    from: fact.entity,
                    to: *target,
                    kind: *relation,
                    source: fact.source,
                    expires_host_ns: fact.expires_host_ns,
                });
            }
        }
        if self.optional_allowed {
            if let Some(descriptor) = self.descriptors.get(&fact.descriptor) {
                let was_active = self.investigations.active();
                let was_transfer = self.investigations.validation_pending();
                if self
                    .episodes
                    .back()
                    .is_some_and(|episode| fact.observed_host_ns >= episode.began_ns)
                {
                    self.forecasts.observe_at(
                        &fact,
                        self.episodes.back().copied(),
                        descriptor.unit,
                        now_host_ns,
                    );
                    self.investigations.observe(
                        &fact,
                        self.identity,
                        self.episodes
                            .back()
                            .map_or(WorkloadClass::Unknown, |e| e.workload),
                        descriptor.unit,
                        now_host_ns,
                    );
                } else if self.investigations.active_series().is_some_and(
                    |(source, generation, entity, metric)| {
                        (source, generation, entity, metric)
                            == (
                                fact.source,
                                fact.source_generation,
                                fact.entity,
                                fact.descriptor,
                            )
                    },
                ) {
                    self.investigations.cancel(now_host_ns);
                }
                self.note_investigation_transition(was_active, was_transfer);
            }
        }
        self.facts.insert(key, fact);
        self.self_model.facts_admitted = self.self_model.facts_admitted.saturating_add(1);
        if existed {
            IngestDisposition::Updated
        } else {
            IngestDisposition::Inserted
        }
    }

    fn record_change(
        &mut self,
        fact: &MachineFact,
        kind: ChangeKind,
        previous: Option<FactValue>,
        current: Option<FactValue>,
        now_ns: u64,
    ) {
        if self.changes.len() >= MAX_EPISODES {
            self.changes.pop_front();
        }
        self.changes.push_back(ChangeSummary {
            revision: self.identity.world.revision,
            host_ns: now_ns,
            entity: fact.entity,
            descriptor: fact.descriptor,
            source: fact.source,
            kind,
            previous,
            current,
        });
    }

    fn validate_ingress(
        &self,
        permit: &ProducerPermit,
        fact: &MachineFact,
        now_ns: u64,
    ) -> IngestDisposition {
        let Some(registered) = self.producers.get(&fact.source) else {
            return IngestDisposition::PermissionRejected;
        };
        // A kernel-scoped permit proves who issued the value, but it cannot
        // override the owner's *later* explicit policy denial. A new
        // registration is mandatory to recover from these hard states.
        // ProducerSilent denotes transient telemetry failure, not denial;
        // its recovery remains valid with the current exact permit.
        if matches!(
            self.source_status.get(&fact.source),
            Some(
                SourceStatus::Disabled | SourceStatus::PermissionDenied | SourceStatus::Unsupported
            )
        ) {
            return IngestDisposition::PermissionRejected;
        }
        if !Arc::ptr_eq(registered, &permit.0)
            || registered.source != fact.source
            || registered.generation != fact.source_generation
            || registered.daemon_epoch != self.identity.world.daemon_epoch
            || registered.consent_revision != self.identity.consent_revision
            || registered.session_revision != self.identity.world.session_revision
            || registered.capability_revision != self.identity.world.capability_revision
            || registered.topology_revision != self.identity.topology_revision
            || !registered.descriptors.contains(&fact.descriptor)
            || matches!(fact.quality, ObservationQuality::Direct) && !registered.direct
        {
            return IngestDisposition::PermissionRejected;
        }
        if !fact.identity.shares_live_scope(&self.identity)
            || fact.identity.world.daemon_epoch != registered.daemon_epoch
            || fact.id.0 == 0
            || fact.entity.0 == 0
        {
            return IngestDisposition::IdentityRejected;
        }
        let Some(descriptor) = self.descriptors.get(&fact.descriptor) else {
            return IngestDisposition::Invalid;
        };
        if fact.observed_host_ns == 0
            || fact.observed_host_ns > now_ns
            || fact.expires_host_ns <= fact.observed_host_ns
            || fact.expires_host_ns - fact.observed_host_ns > descriptor.ttl_ns
        {
            return IngestDisposition::Invalid;
        }
        if matches!(fact.source, SourceId(1) | SourceId(6))
            && fact.quality == ObservationQuality::Direct
            && (fact.identity.world.thermal_revision != self.identity.world.thermal_revision
                || self
                    .thermal_scope_started_ns
                    .is_some_and(|cut| fact.observed_host_ns < cut))
        {
            return IngestDisposition::IdentityRejected;
        }
        if now_ns >= fact.expires_host_ns {
            return IngestDisposition::Expired;
        }
        if !fact.confidence.is_finite() || !(0.0..=1.0).contains(&fact.confidence) {
            return IngestDisposition::Invalid;
        }
        if (fact.quality == ObservationQuality::Unavailable) != fact.value.is_none() {
            return IngestDisposition::Invalid;
        }
        if !self.validate_value(descriptor, &fact.value) {
            return IngestDisposition::Invalid;
        }
        if let Some(last) = self.last_sequence.get(&fact.source) {
            if fact.sequence < *last {
                return IngestDisposition::OutOfOrder;
            }
            if fact.sequence == *last {
                return IngestDisposition::Duplicate;
            }
        }
        IngestDisposition::Inserted
    }

    fn validate_value(&self, descriptor: &FactDescriptor, value: &Option<FactValue>) -> bool {
        match (descriptor.kind, value) {
            (_, None) => true,
            (ValueKind::Scalar, Some(FactValue::Scalar { value })) => {
                value.is_finite() && *value >= descriptor.minimum && *value <= descriptor.maximum
            }
            (ValueKind::Count, Some(FactValue::Count { value })) => {
                *value as f64 <= descriptor.maximum
            }
            (ValueKind::State, Some(FactValue::State { value })) => {
                f64::from(*value) <= descriptor.maximum
            }
            (ValueKind::Relation, Some(FactValue::Relation { target, relation })) => {
                *target != EntityId(0)
                    && *relation != RelationKind::VerifiedDependency
                    && (descriptor.id != DESC_PARENT || *relation == RelationKind::ParentOf)
                    && (descriptor.id != DESC_DISPLAY_ATTACHED
                        || *relation == RelationKind::AttachedTo)
                    && self.entities.contains_key(target)
            }
            _ => false,
        }
    }

    /// Synchronize the clock, permissions and episode before admitting this
    /// cycle's observations. No snapshot is cloned until publication.
    pub fn begin_cycle(&mut self, input: UnderstandingCycleInput) -> bool {
        if input.identity.world.daemon_epoch != self.identity.world.daemon_epoch
            || input.identity.world.revision < self.identity.world.revision
            // Saturating episode IDs repeat the same experimental partition
            // and independent-episode identity. Never manufacture a second
            // EpisodeSummary with the same u64::MAX ordinal.
            || ((self.last_workload != Some(input.workload) || self.episodes.is_empty())
                && self.next_episode == u64::MAX)
        {
            return false;
        }
        let previous_identity = self.identity;
        let was_optional = self.optional_allowed;
        let hard_context_changed = !previous_identity.shares_live_scope(&input.identity);
        let thermal_changed =
            previous_identity.world.thermal_revision != input.identity.world.thermal_revision;
        if thermal_changed {
            self.thermal_scope_started_ns = Some(input.now_host_ns);
        } else if hard_context_changed {
            self.thermal_scope_started_ns = None;
        }
        if hard_context_changed
            || self
                .last_workload
                .is_some_and(|previous| previous != input.workload)
            || previous_identity.world.workload_id != input.identity.world.workload_id
            || previous_identity.world.thermal_revision != input.identity.world.thermal_revision
            || input.identity.world.kill_switch
            || input.identity.world.sleeping
        {
            self.joint_resources
                .retire(JointResourceCensor::ContextChanged);
        } else if !input.optional_work_allowed {
            self.joint_resources
                .retire(JointResourceCensor::OptionalWorkBlocked);
        }
        self.joint_resources.tick(input.now_host_ns);
        if thermal_changed && !hard_context_changed {
            // Joint was already retired. Forecast qualification/holdout must
            // independently retire even though generic Direct facts retain
            // their descriptive TTL across the same live producer epoch.
            self.forecasts.censor_and_reset_on_thermal_boundary();
            self.technical_tasks.reset_scope();
            let before_exploration = self.investigations.active();
            let before_transfer = self.investigations.validation_pending();
            self.investigations
                .censor_pending_on_context_boundary(input.now_host_ns);
            self.note_investigation_transition(before_exploration, before_transfer);
        }
        if self.last_workload.is_some()
            && (self.last_workload != Some(input.workload)
                || previous_identity.world.workload_id != input.identity.world.workload_id)
        {
            self.technical_tasks.reset_scope();
            self.forecasts.censor_pending_on_context_boundary();
            let before_exploration = self.investigations.active();
            let before_transfer = self.investigations.validation_pending();
            self.investigations
                .censor_pending_on_context_boundary(input.now_host_ns);
            self.note_investigation_transition(before_exploration, before_transfer);
        }
        self.identity = input.identity;
        self.optional_allowed = input.optional_work_allowed
            && !input.identity.world.kill_switch
            && !input.identity.world.sleeping;
        if was_optional && !self.optional_allowed {
            self.technical_tasks.reset_scope();
            self.forecasts.censor_pending();
            if self.investigations.active_series().is_some() {
                let was_active = self.investigations.active();
                let was_transfer = self.investigations.validation_pending();
                self.investigations.cancel(input.now_host_ns);
                self.note_investigation_transition(was_active, was_transfer);
            }
        }
        if hard_context_changed {
            self.technical_tasks.reset_scope();
            self.forecasts.reset_live_forecasts();
            let invalidated: Vec<_> = self.facts.values().cloned().collect();
            for fact in &invalidated {
                self.record_change(
                    fact,
                    ChangeKind::Invalidated,
                    fact.value.clone(),
                    None,
                    input.now_host_ns,
                );
            }
            self.facts.clear();
            self.relations.clear();
            self.entities.clear();
            self.services.clear();
            self.research.clear();
            if self.investigations.active_series().is_some() {
                let was_active = self.investigations.active();
                let was_transfer = self.investigations.validation_pending();
                self.investigations.cancel(input.now_host_ns);
                self.note_investigation_transition(was_active, was_transfer);
            }
            for status in self.source_status.values_mut() {
                if *status == SourceStatus::Verified {
                    *status = SourceStatus::Stale;
                }
            }
        }
        let expired: Vec<_> = self
            .facts
            .values()
            .filter(|fact| fact.expires_host_ns <= input.now_host_ns)
            .cloned()
            .collect();
        for fact in &expired {
            self.record_change(
                fact,
                ChangeKind::Expired,
                fact.value.clone(),
                None,
                input.now_host_ns,
            );
        }
        self.facts.retain(|_, fact| {
            fact.expires_host_ns > input.now_host_ns
                && fact.identity.shares_live_scope(&input.identity)
        });
        // A still-active producer can lose one metric while its other facts
        // keep the source Verified. Expiry must revoke admission per exact
        // series, not only after *all* facts from the producer disappear.
        let live_series_facts = self
            .facts
            .values()
            .filter(|fact| fact.value.is_some() && fact.quality == ObservationQuality::Direct)
            .map(|fact| {
                (
                    fact.source,
                    fact.source_generation,
                    fact.entity,
                    fact.descriptor,
                )
            })
            .collect::<BTreeSet<_>>();
        let sources_with_live_direct = live_series_facts
            .iter()
            .map(|(source, _, _, _)| *source)
            .collect::<BTreeSet<_>>();
        self.forecasts.park_missing_live_facts(&live_series_facts);
        self.services.retain(|entity, service| {
            service.expires_ns > input.now_host_ns
                && self.facts.values().any(|fact| {
                    fact.entity == *entity
                        && fact.source == service.source
                        && fact.source_generation == service.source_generation
                })
        });
        self.research.retain(|insight| {
            insight.expires_ns > input.now_host_ns
                && self.facts.values().any(|fact| {
                    fact.source == insight.source
                        && fact.source_generation == insight.source_generation
                        && fact.id == insight.source_fact
                })
        });
        let entities = self
            .facts
            .values()
            .map(|fact| fact.entity)
            .collect::<BTreeSet<_>>();
        self.relations.retain(|rel| {
            rel.expires_host_ns > input.now_host_ns
                && entities.contains(&rel.from)
                && entities.contains(&rel.to)
        });
        if hard_context_changed || !expired.is_empty() || self.entities.len() != entities.len() {
            self.reconstruct_entities();
        }
        let newly_silent: Vec<_> = self
            .source_status
            .iter()
            .filter(|(source, status)| {
                matches!(status, SourceStatus::Verified | SourceStatus::Partial)
                    && !sources_with_live_direct.contains(*source)
            })
            .filter_map(|(source, _)| {
                self.producers
                    .get(source)
                    .map(|producer| (*source, producer.generation))
            })
            .collect();
        for (source, generation) in newly_silent {
            self.forecasts.park_silent_source(source, generation);
            self.source_status.insert(source, SourceStatus::Stale);
            self.research.retain(|insight| insight.source != source);
        }
        self.retire_unbacked_investigation(input.now_host_ns);
        if self.last_workload != Some(input.workload) || self.episodes.is_empty() {
            if self.episodes.len() == MAX_EPISODES {
                self.episodes.pop_front();
            }
            self.episodes.push_back(EpisodeSummary {
                id: self.next_episode,
                workload: input.workload,
                began_ns: input.now_host_ns,
                ended_ns: input.now_host_ns,
                world_revision: input.identity.world.revision,
            });
            self.next_episode = self.next_episode.saturating_add(1);
            self.last_workload = Some(input.workload);
        } else if let Some(episode) = self.episodes.back_mut() {
            episode.ended_ns = input.now_host_ns;
        }
        self.self_model.optional_work_allowed = self.optional_allowed;
        self.self_model.cycle_p95_ms = input
            .cycle_p95_ms
            .filter(|value| value.is_finite() && *value >= 0.0);
        self.last_retirement_pass_ns = input.now_host_ns;
        true
    }

    fn retire_unbacked_investigation(&mut self, now_ns: u64) {
        let stale = self.investigations.active_series().is_some_and(
            |(source, generation, entity, descriptor)| {
                !matches!(
                    self.source_status.get(&source),
                    Some(SourceStatus::Verified | SourceStatus::Partial)
                ) || !self.has_live_direct_series(source, generation, entity, descriptor, now_ns)
            },
        );
        let was_active = self.investigations.active();
        let was_transfer = self.investigations.validation_pending();
        if stale {
            self.investigations.cancel(now_ns);
        } else {
            self.investigations.expire(now_ns);
        }
        self.note_investigation_transition(was_active, was_transfer);
    }

    /// Owner-only publication may happen well after the last world cycle.
    /// Expiry must still retire facts and their derived authority, without
    /// inventing an episode, observing the world or refreshing their TTL.
    /// Normal begin_cycle already retired its expirations, so the common
    /// post-world publication only pays for the cheap absence check.
    fn retire_expired_for_publication(&mut self, now_host_ns: u64) {
        self.joint_resources.tick(now_host_ns);
        // The normal daemon path has JUST completed the full TTL sweep in
        // begin_cycle(T). Every subsequent ingest at T is validated with
        // expires>T, so another O(MAX_FACTS) scan at the exact same T adds
        // no correctness. A later owner-only publication T+delta must still
        // sweep and invalidate; never advance provenance by this shortcut.
        if now_host_ns != 0 && self.last_retirement_pass_ns == now_host_ns {
            return;
        }
        let expired: Vec<_> = self
            .facts
            .values()
            .filter(|fact| fact.expires_host_ns <= now_host_ns)
            .cloned()
            .collect();
        if expired.is_empty() {
            self.last_retirement_pass_ns = now_host_ns;
            return;
        }
        for fact in &expired {
            self.record_change(
                fact,
                ChangeKind::Expired,
                fact.value.clone(),
                None,
                now_host_ns,
            );
        }
        self.facts
            .retain(|_, fact| fact.expires_host_ns > now_host_ns);
        let live_series_facts = self
            .facts
            .values()
            .filter(|fact| {
                fact.value.is_some()
                    && fact.quality == ObservationQuality::Direct
                    && fact.observed_host_ns > 0
                    && fact.observed_host_ns <= now_host_ns
                    && fact.identity.shares_live_scope(&self.identity)
            })
            .map(|fact| {
                (
                    fact.source,
                    fact.source_generation,
                    fact.entity,
                    fact.descriptor,
                )
            })
            .collect::<BTreeSet<_>>();
        self.forecasts.park_missing_live_facts(&live_series_facts);
        self.services.retain(|entity, service| {
            service.expires_ns > now_host_ns
                && self.facts.values().any(|fact| {
                    fact.entity == *entity
                        && fact.source == service.source
                        && fact.source_generation == service.source_generation
                })
        });
        self.research.retain(|insight| {
            insight.expires_ns > now_host_ns
                && self.facts.values().any(|fact| {
                    fact.source == insight.source
                        && fact.source_generation == insight.source_generation
                        && fact.id == insight.source_fact
                })
        });
        let entities = self
            .facts
            .values()
            .map(|fact| fact.entity)
            .collect::<BTreeSet<_>>();
        self.relations.retain(|rel| {
            rel.expires_host_ns > now_host_ns
                && entities.contains(&rel.from)
                && entities.contains(&rel.to)
        });
        self.reconstruct_entities();
        let newly_silent = self
            .source_status
            .iter()
            .filter(|(source, status)| {
                matches!(status, SourceStatus::Verified | SourceStatus::Partial)
                    && !live_series_facts
                        .iter()
                        .any(|(live, _, _, _)| live == *source)
            })
            .filter_map(|(source, _)| {
                self.producers
                    .get(source)
                    .map(|producer| (*source, producer.generation))
            })
            .collect::<Vec<_>>();
        for (source, generation) in newly_silent {
            self.forecasts.park_silent_source(source, generation);
            self.source_status.insert(source, SourceStatus::Stale);
            self.research.retain(|insight| insight.source != source);
        }
        self.retire_unbacked_investigation(now_host_ns);
        self.last_retirement_pass_ns = now_host_ns;
    }

    /// Publish following a real accepted technical-world cycle.
    pub fn publish_cycle(&mut self, now_host_ns: u64) -> Arc<MachineUnderstandingSnapshot> {
        self.publish_owner_only(now_host_ns, now_host_ns)
    }

    /// Owner metadata may change at a time distinct from the last world
    /// observation. Retire expired evidence using the REAL publication clock,
    /// but never mint a world sample or a new freshness watermark. Both the
    /// runtime's cached view and the daemon's returned Arc share this stamp;
    /// rewriting only an Arc clone would leave a stale-authority side door.
    pub fn publish_owner_only(
        &mut self,
        now_host_ns: u64,
        last_observed_world_ns: u64,
    ) -> Arc<MachineUnderstandingSnapshot> {
        self.technical_tasks.expire(now_host_ns);
        self.joint_resources.tick(now_host_ns);
        self.retire_expired_for_publication(now_host_ns);
        self.self_model.forecast_resolved = self.forecasts.resolved();
        self.self_model.predictor_evictions = self.forecasts.evicted_total();
        let mut snapshot = self.compose_snapshot(now_host_ns);
        snapshot.watermark_ns =
            if last_observed_world_ns > 0 && last_observed_world_ns <= now_host_ns {
                last_observed_world_ns
            } else {
                0
            };
        // The world-sample marker belongs to the REAL sampled tick, never to
        // this possibly metadata-only publication. Do not renew it after 1s.
        // A research worker terminal has a SEPARATE original completion clock
        // and 5s TTL: do not erase its independently valid measured wall cost.
        // The subsequent readiness.at() expires each component by its own
        // original timestamp and fails closed if the whole snapshot is stale.
        if snapshot.watermark_ns == 0
            || now_host_ns.saturating_sub(snapshot.watermark_ns) > 1_000_000_000
        {
            snapshot.evolutionary_readiness.cost.sampled_world_ns = None;
        } else {
            snapshot.evolutionary_readiness.cost.sampled_world_ns = Some(snapshot.watermark_ns);
        }
        // compose_snapshot uses publication time for its one-second cells.
        // That is legitimate after a real world cycle, but owner metadata
        // alone MUST NOT renew a historical Direct p95/cost (or Derived
        // coverage/predictive cell) into UnifiedState's accepted projection.
        // Bound every cell by the original world-sample deadline, which is
        // also checked by UnderstandingProjection::accepted_for.
        if snapshot.watermark_ns != now_host_ns {
            let observed_deadline = snapshot.watermark_ns.saturating_add(1_000_000_000);
            for cell in &mut snapshot.projection.slots {
                if let Some(mut current) = *cell {
                    current.expires_host_ns = current.expires_host_ns.min(observed_deadline);
                    *cell = (snapshot.watermark_ns > 0 && current.expires_host_ns > now_host_ns)
                        .then_some(current);
                }
            }
            if snapshot.projection.slots[2].is_none() {
                snapshot.projection.promoted_interval_width = None;
            }
        }
        let stale_readiness = snapshot.watermark_ns == 0
            || now_host_ns < snapshot.watermark_ns
            || now_host_ns.saturating_sub(snapshot.watermark_ns) > 5_000_000_000;
        snapshot.evolutionary_readiness =
            snapshot
                .evolutionary_readiness
                .at(now_host_ns, stale_readiness, &snapshot.coverage);
        // Self-model counters remain historical, but current instantaneous
        // costs must use the exact same original clocks as readiness.
        snapshot.self_model.own_cycle_us = snapshot.evolutionary_readiness.cost.own_cycle_us;
        snapshot.self_model.own_rss_bytes = snapshot.evolutionary_readiness.cost.own_rss_bytes;
        snapshot.self_model.own_cpu_percent = snapshot.evolutionary_readiness.cost.own_cpu_percent;
        self.published = Arc::new(snapshot);
        Arc::clone(&self.published)
    }

    pub fn advance(&mut self, input: UnderstandingCycleInput) -> Arc<MachineUnderstandingSnapshot> {
        if !self.begin_cycle(input.clone()) {
            return Arc::clone(&self.published);
        }
        self.publish_cycle(input.now_host_ns)
    }

    fn reconstruct_entities(&mut self) {
        let mut live = BTreeMap::new();
        for fact in self
            .facts
            .values()
            .filter(|fact| fact.value.is_some() && fact.quality != ObservationQuality::Unavailable)
        {
            live.entry(fact.entity)
                .and_modify(|entry: &mut EntitySummary| {
                    entry.last_observed_ns = entry.last_observed_ns.max(fact.observed_host_ns)
                })
                .or_insert(EntitySummary {
                    id: fact.entity,
                    kind: fact.entity_kind,
                    last_observed_ns: fact.observed_host_ns,
                    fresh: true,
                });
        }
        self.entities = live;
    }

    fn compose_snapshot(&self, now_host_ns: u64) -> MachineUnderstandingSnapshot {
        debug_assert!(self.forecasts.candidates().len() <= MAX_ACTIVE_CANDIDATES);
        let mut projection = UnderstandingProjection::new(self.identity);
        let applicable = self
            .producers
            .values()
            .flat_map(|producer| producer.descriptors.iter())
            .copied()
            .collect::<BTreeSet<_>>();
        let fresh = self
            .facts
            .values()
            .filter(|fact| fact.value.is_some() && fact.quality != ObservationQuality::Unavailable)
            .map(|fact| fact.descriptor)
            .collect::<BTreeSet<_>>();
        let direct = self
            .facts
            .values()
            .filter(|fact| fact.value.is_some() && fact.quality == ObservationQuality::Direct)
            .map(|fact| fact.descriptor)
            .collect::<BTreeSet<_>>();
        if !applicable.is_empty() {
            let denom = applicable.len() as f32;
            projection.slots[0] = Some(ProjectionCell {
                value: fresh.intersection(&applicable).count() as f32 / denom,
                unit: Unit::Fraction,
                quality: ObservationQuality::Derived,
                expires_host_ns: now_host_ns.saturating_add(1_000_000_000),
            });
            projection.slots[1] = Some(ProjectionCell {
                value: direct.intersection(&applicable).count() as f32 / denom,
                unit: Unit::Fraction,
                quality: ObservationQuality::Derived,
                expires_host_ns: now_host_ns.saturating_add(1_000_000_000),
            });
        }
        if let Some(p95) = self.self_model.cycle_p95_ms {
            projection.slots[7] = Some(ProjectionCell {
                value: (p95 / 75.0).clamp(0.0, 1.0),
                unit: Unit::Fraction,
                // This is a derived ratio of a rolling p95 window, not UX
                // latency or an independent Direct observation.
                quality: ObservationQuality::Derived,
                expires_host_ns: now_host_ns.saturating_add(1_000_000_000),
            });
        }
        let forecasts = self.forecasts.forecasts(now_host_ns);
        let scored_descriptors = self
            .forecasts
            .scores()
            .into_iter()
            .filter(|s| s.resolved >= 32)
            .map(|s| s.descriptor)
            .collect::<BTreeSet<_>>();
        let mut intervals = forecasts
            .iter()
            .filter_map(|forecast| {
                if forecast.descriptor == DESC_PROCESS_MEMORY {
                    // Bytes / u64::MAX is not a calibrated dimensionless
                    // Core uncertainty interval. Keep RSS prediction read-only.
                    return None;
                }
                if !scored_descriptors.contains(&forecast.descriptor) {
                    return None;
                }
                let descriptor = self.descriptors.get(&forecast.descriptor)?;
                let range = descriptor.maximum - descriptor.minimum;
                (range > 0.0 && range.is_finite()).then_some(
                    ((forecast.interval_high - forecast.interval_low) / range).clamp(0.0, 1.0)
                        as f32,
                )
            })
            .take(16)
            .collect::<Vec<_>>();
        intervals.sort_by(f32::total_cmp);
        if let Some(&median) = intervals.get(intervals.len() / 2) {
            projection.slots[2] = Some(ProjectionCell {
                value: median,
                unit: Unit::Fraction,
                quality: ObservationQuality::Derived,
                expires_host_ns: now_host_ns.saturating_add(1_000_000_000),
            });
        }
        // An admitted pressure series must never lend its authority to a
        // different PID/entity/producer using the same descriptor ID.
        let promoted = self.forecasts.active_forecast_keys(
            self.identity.world.workload_id,
            self.identity.world.thermal_revision,
        );
        let mut promoted_intervals = forecasts
            .iter()
            .filter_map(|forecast| {
                if forecast.descriptor == DESC_PROCESS_MEMORY {
                    return None;
                }
                if !promoted.contains(&(
                    forecast.entity,
                    forecast.descriptor,
                    forecast.source,
                    forecast.source_generation,
                )) {
                    return None;
                }
                let descriptor = self.descriptors.get(&forecast.descriptor)?;
                let range = descriptor.maximum - descriptor.minimum;
                (range > 0.0 && range.is_finite()).then_some(
                    ((forecast.interval_high - forecast.interval_low) / range).clamp(0.0, 1.0)
                        as f32,
                )
            })
            .take(16)
            .collect::<Vec<_>>();
        promoted_intervals.sort_by(f32::total_cmp);
        projection.promoted_interval_width = promoted_intervals
            .get(promoted_intervals.len() / 2)
            .copied();
        if let Some(anomaly) = self.forecasts.anomaly_fraction() {
            projection.slots[3] = Some(ProjectionCell {
                value: anomaly.clamp(0.0, 1.0),
                unit: Unit::Fraction,
                quality: ObservationQuality::Derived,
                expires_host_ns: now_host_ns.saturating_add(1_000_000_000),
            });
        }
        let mut coverage = self.source_status.clone();
        let mut source_census = BTreeMap::new();
        for (&source, &(expected, observed_at)) in &self.source_expected {
            let census_ttl_ns = match source {
                // A PID census must not outlive the native Direct RSS facts
                // used to form its observed numerator. Otherwise 2s idle
                // polling and 8-cycle refresh produce an apparent 0/726
                // for five more seconds after all actual facts have expired.
                SourceId(1) => 5_000_000_000,
                SourceId(5) => 35_000_000_000,
                _ => 10_000_000_000,
            };
            if now_host_ns.saturating_sub(observed_at) > census_ttl_ns {
                if matches!(
                    coverage.get(&source),
                    Some(SourceStatus::Verified | SourceStatus::Partial)
                ) {
                    // The population denominator belongs to the last real
                    // process-table census and is no longer valid. Native XNU
                    // RSS can nevertheless be read independently between
                    // censuses. Keep that live DIRECT evidence as PARTIAL
                    // coverage, never a fabricated up-to-date N/N census.
                    // Denied, failed or expired native observations remain
                    // Stale; a hard-disabled source is not promoted.
                    let fresh_native_process = source == SourceId(1)
                        && self.producers.get(&source).is_some_and(|producer| {
                            self.facts.values().any(|fact| {
                                fact.source == source
                                    && fact.source_generation == producer.generation
                                    && fact.descriptor == DESC_PROCESS_MEMORY
                                    && fact.entity_kind == EntityKind::ProcessInstance
                                    && fact.value.is_some()
                                    && fact.quality == ObservationQuality::Direct
                                    && fact.observed_host_ns > 0
                                    && fact.observed_host_ns <= now_host_ns
                                    && fact.expires_host_ns > now_host_ns
                                    && fact.identity.shares_live_scope(&self.identity)
                                    && fact.identity.world.workload_id
                                        == self.identity.world.workload_id
                            })
                        });
                    coverage.insert(
                        source,
                        if fresh_native_process {
                            SourceStatus::Partial
                        } else {
                            SourceStatus::Stale
                        },
                    );
                }
                continue;
            }
            let observed = self
                .facts
                .values()
                .filter(|fact| {
                    fact.source == source
                        && fact.entity_kind
                            == if source == SourceId(5) {
                                EntityKind::ServiceProcess
                            } else {
                                EntityKind::ProcessInstance
                            }
                        && fact.value.is_some()
                        && fact.quality == ObservationQuality::Direct
                })
                .map(|fact| fact.entity)
                .collect::<BTreeSet<_>>()
                .len();
            source_census.insert(
                source,
                SourceCensus {
                    observed_entities: observed.min(u32::MAX as usize) as u32,
                    expected_entities: expected,
                    observed_at_host_ns: observed_at,
                },
            );
            if observed < expected as usize
                && coverage.get(&source) == Some(&SourceStatus::Verified)
            {
                coverage.insert(source, SourceStatus::Partial);
            }
        }
        let gaps = coverage
            .values()
            .filter_map(|status| match status {
                SourceStatus::Verified => None,
                SourceStatus::Partial => Some(CoverageGap::PartialInventory),
                SourceStatus::Stale => Some(CoverageGap::Stale),
                SourceStatus::Disabled => Some(CoverageGap::Disabled),
                SourceStatus::PermissionDenied => Some(CoverageGap::PermissionDenied),
                SourceStatus::ProducerSilent => Some(CoverageGap::ProducerSilent),
                SourceStatus::Unsupported => Some(CoverageGap::Unsupported),
            })
            .take(MAX_GAPS)
            .collect();
        let query_claims: Vec<GroundedClaim> = self
            .facts
            .values()
            .map(|fact| GroundedClaim {
                fact: Some(fact.id),
                entity: Some(fact.entity),
                descriptor: Some(fact.descriptor),
                unit: self
                    .descriptors
                    .get(&fact.descriptor)
                    .map(|descriptor| descriptor.unit),
                knowledge: KnowledgeClass::Observed,
                quality: fact.quality,
                source: Some(fact.source),
                source_generation: Some(fact.source_generation),
                source_sequence: Some(fact.sequence),
                workload_id: Some(fact.identity.world.workload_id),
                confidence: Some(fact.confidence),
                evidence: fact.evidence,
                observed_ns: fact.observed_host_ns,
                expires_host_ns: fact.expires_host_ns,
                value: fact.value.clone(),
            })
            .collect();
        // Workload-context observations are NOT independent task attempts.
        // A producer with trustworthy task begin/terminal/host origin does
        // not yet exist, so readiness explicitly abstains from all such
        // claims even if hundreds of temporally separated buckets exist.
        let temporal_bucket_deadlines_ns: Vec<u64> = self
            .investigations
            .reports()
            .iter()
            .filter(|report| {
                report.source_generation > 0
                    && self.producers.get(&report.source).is_some_and(|producer| {
                        producer.direct
                            && producer.generation == report.source_generation
                            && producer.daemon_epoch == self.identity.world.daemon_epoch
                    })
                    && matches!(
                        self.source_status.get(&report.source),
                        Some(SourceStatus::Verified | SourceStatus::Partial)
                    )
            })
            .flat_map(|report| {
                report.outcome_receipts.iter().filter(move |receipt| {
                    receipt.source == report.source
                        && receipt.source_generation == report.source_generation
                        && receipt.daemon_epoch == self.identity.world.daemon_epoch
                        && receipt.workload_id == self.identity.world.workload_id
                        && self.episodes.back().is_some_and(|episode| {
                            episode.workload == receipt.workload
                                && receipt.issued_ns >= episode.began_ns
                                && receipt.resolved_ns >= episode.began_ns
                                && receipt.ingested_ns >= episode.began_ns
                        })
                        && receipt.ingested_ns <= now_host_ns
                        && now_host_ns.saturating_sub(receipt.ingested_ns) <= 5_000_000_000
                        && self
                            .facts
                            .get(&(receipt.source, receipt.entity, receipt.descriptor, 0))
                            .is_some_and(|fact| {
                                fact.id == receipt.resolved_fact
                                    && fact.sequence == receipt.resolved_sequence
                                    && fact.observed_host_ns == receipt.resolved_ns
                                    && fact.source_generation == receipt.source_generation
                                    && fact.quality == ObservationQuality::Direct
                                    && fact.expires_host_ns > now_host_ns
                                    && fact.identity.shares_live_scope(&self.identity)
                                    && fact.identity.world.workload_id == receipt.workload_id
                            })
                })
            })
            .filter_map(|receipt| {
                self.facts
                    .get(&(receipt.source, receipt.entity, receipt.descriptor, 0))
                    .map(|fact| {
                        fact.expires_host_ns
                            .min(receipt.ingested_ns.saturating_add(5_000_000_000))
                    })
            })
            .collect();
        let observed_temporal_buckets =
            temporal_bucket_deadlines_ns.len().min(u16::MAX as usize) as u16;
        let temporal_buckets_expires_ns = temporal_bucket_deadlines_ns.iter().copied().min();
        let research_job = self
            .research
            .iter()
            .filter(|insight| {
                insight.expires_ns > now_host_ns
                    && matches!(
                        self.source_status.get(&insight.source),
                        Some(SourceStatus::Verified | SourceStatus::Partial)
                    )
            })
            .max_by_key(|insight| insight.observed_ns)
            .cloned();
        let mut evolutionary_readiness = super::readiness::EvolutionaryReadiness::from_owner_facts(
            self.facts.values(),
            &coverage,
            self.identity,
            self.episodes.back().map(|episode| episode.began_ns),
            now_host_ns,
            observed_temporal_buckets,
            super::readiness::ObservedResearchCost {
                sampled_world_ns: None,
                own_cycle_us: self.self_model.own_cycle_us,
                own_cycle_sampled_world_ns: self.own_cycle_sampled_world_ns,
                own_rss_bytes: self.self_model.own_rss_bytes,
                own_cpu_percent: self
                    .self_model
                    .own_cpu_percent
                    .filter(|cpu| cpu.is_finite() && *cpu >= 0.0),
                own_resources_sampled_world_ns: self.own_resources_sampled_world_ns,
                research_job_wall_us: research_job.as_ref().map(|insight| insight.evaluated_us),
                research_job_observed_host_ns: research_job
                    .as_ref()
                    .map(|insight| insight.observed_ns),
                research_job_expires_host_ns: research_job
                    .as_ref()
                    .map(|insight| insight.expires_ns),
            },
        );
        evolutionary_readiness.temporal_buckets_expires_ns = temporal_buckets_expires_ns;
        evolutionary_readiness.temporal_bucket_deadlines_ns = temporal_bucket_deadlines_ns;
        MachineUnderstandingSnapshot {
            schema_version: SCHEMA_VERSION,
            identity: self.identity,
            watermark_ns: now_host_ns,
            coverage,
            source_census,
            service_labels: self
                .services
                .values()
                .filter(|service| service.expires_ns > now_host_ns)
                .take(32)
                .cloned()
                .collect(),
            research_insights: self
                .research
                .iter()
                .filter(|insight| insight.expires_ns > now_host_ns)
                .cloned()
                .collect(),
            entities: self.entities.values().copied().take(MAX_NODES).collect(),
            relations: self.relations.iter().copied().take(MAX_RELATIONS).collect(),
            episodes: self.episodes.iter().copied().collect(),
            changes: self.changes.iter().cloned().collect(),
            projection,
            self_model: self.self_model,
            gaps,
            forecasts,
            forecast_scores: self.forecasts.scores(),
            expansions: self.forecasts.candidates(),
            investigations: self.investigations.reports(),
            research_portfolio: self
                .investigations
                .portfolio_reports()
                .filter(|reports| {
                    // Retained descriptions may survive a revoked source,
                    // but must not become new learning-policy evidence.
                    reports.iter().all(|report| {
                        self.producers.get(&report.source).is_some_and(|producer| {
                            producer.direct
                                && producer.generation == report.source_generation
                                && producer.daemon_epoch == self.identity.world.daemon_epoch
                        }) && matches!(
                            self.source_status.get(&report.source),
                            Some(SourceStatus::Verified | SourceStatus::Partial)
                        )
                    })
                })
                .map_or_else(super::portfolio::ResearchPortfolio::default, |reports| {
                    super::portfolio::evaluate_real_series_portfolio(&reports)
                }),
            evolutionary_readiness,
            joint_resource_evidence: self.joint_resources.evidence(),
            technical_task_evidence: self.technical_tasks.evidence(),
            scenario_priors: self.forecasts.scenario_priors(now_host_ns),
            recent_claims: query_claims
                .iter()
                .take(MAX_QUERY_CLAIMS)
                .cloned()
                .collect(),
            query_claims,
            truncated_facts: self.facts.len() > MAX_QUERY_CLAIMS,
        }
    }

    pub fn snapshot(&self) -> Arc<MachineUnderstandingSnapshot> {
        Arc::clone(&self.published)
    }

    pub fn answer(&self, query: UnderstandingQuery) -> UnderstandingAnswer {
        let mut response = UnderstandingAnswer {
            identity: self.identity,
            claims: Vec::new(),
            missing: self.published.gaps.clone(),
            truncated: false,
        };
        let source_facts: Vec<&MachineFact> = match query {
            UnderstandingQuery::Inventory | UnderstandingQuery::InventoryPage { .. } => {
                self.facts.values().collect()
            }
            UnderstandingQuery::ExplainClaim { fact } => self
                .facts
                .values()
                .filter(|record| record.id == fact)
                .collect(),
            UnderstandingQuery::ExplainEntity { entity, max_hops } => {
                let max_hops = max_hops.min(3);
                let mut related = BTreeSet::from([entity]);
                for _ in 0..max_hops {
                    let mut next = related.clone();
                    for edge in &self.relations {
                        if related.contains(&edge.from) {
                            next.insert(edge.to);
                        }
                    }
                    if next.len() > 128 {
                        response.truncated = true;
                        break;
                    }
                    related = next;
                }
                self.facts
                    .values()
                    .filter(|fact| related.contains(&fact.entity))
                    .collect()
            }
            UnderstandingQuery::ExplainChange {
                from_revision,
                to_revision,
            } => {
                if to_revision <= from_revision {
                    response.missing.push(CoverageGap::SemanticUnknown);
                }
                self.facts
                    .values()
                    .filter(|fact| {
                        fact.identity.world.revision > from_revision
                            && fact.identity.world.revision <= to_revision
                    })
                    .collect()
            }
            UnderstandingQuery::CurrentWorkflow => self
                .facts
                .values()
                .filter(|fact| {
                    matches!(
                        fact.entity_kind,
                        EntityKind::ProcessInstance | EntityKind::Session
                    )
                })
                .collect(),
            UnderstandingQuery::Predict { descriptor } => {
                // The immutable published snapshot has the exact same typed
                // projections used by Unix IPC (including RSS Count(Bytes),
                // issued workload and expiry). Never maintain a second,
                // weaker Scalar/authority-free prediction representation.
                return self
                    .published
                    .answer_at(
                        UnderstandingQuery::Predict { descriptor },
                        self.published.watermark_ns,
                    )
                    .answer;
            }
            UnderstandingQuery::Scenario { .. }
            | UnderstandingQuery::ExplainExpansion { .. }
            | UnderstandingQuery::ExplainSelf
            | UnderstandingQuery::KnowledgeGaps => Vec::new(),
        };
        response.truncated |= source_facts.len() > MAX_QUERY_CLAIMS;
        response
            .claims
            .extend(source_facts.into_iter().take(MAX_QUERY_CLAIMS).map(|fact| {
                GroundedClaim {
                    fact: Some(fact.id),
                    entity: Some(fact.entity),
                    descriptor: Some(fact.descriptor),
                    unit: self
                        .descriptors
                        .get(&fact.descriptor)
                        .map(|descriptor| descriptor.unit),
                    knowledge: KnowledgeClass::Observed,
                    quality: fact.quality,
                    source: Some(fact.source),
                    source_generation: Some(fact.source_generation),
                    source_sequence: Some(fact.sequence),
                    workload_id: Some(fact.identity.world.workload_id),
                    confidence: Some(fact.confidence),
                    evidence: fact.evidence,
                    observed_ns: fact.observed_host_ns,
                    expires_host_ns: fact.expires_host_ns,
                    value: fact.value.clone(),
                }
            }));
        response
    }

    pub(crate) fn historical_episodes(&self) -> Vec<EpisodeSummary> {
        self.episodes.iter().copied().collect()
    }

    pub(crate) fn forecasts_for_checkpoint(&self) -> ForecastBook {
        self.forecasts.clone()
    }

    pub(crate) fn investigations_for_checkpoint(&self) -> Vec<InvestigationSummary> {
        self.investigations.completed()
    }

    pub(crate) fn technical_tasks_for_checkpoint(&self) -> Vec<TechnicalTaskTerminal> {
        self.technical_tasks.checkpoint_terminals()
    }

    pub(crate) fn restore_history(
        &mut self,
        episodes: Vec<EpisodeSummary>,
        mut forecasts: ForecastBook,
        investigations: Vec<InvestigationSummary>,
        technical_tasks: Vec<TechnicalTaskTerminal>,
    ) {
        self.episodes = episodes.into_iter().take(MAX_EPISODES).collect();
        self.next_episode = self.episodes.back().map_or(1, |e| e.id.saturating_add(1));
        // The first LIVE workload after a cold restart has no same-epoch
        // predictor: restored models are historical/retired and old producer
        // permits are gone. Do not place that whole (possibly unbounded)
        // workload into the predeclared evaluation-only partition, where
        // ForecastBook rightly refuses to bootstrap from a holdout label.
        // Reserve its numeric ordinal without creating an EpisodeSummary or
        // claiming a sample. Only a genuine begin_cycle may create the next
        // TRAINING episode, and subsequent episodes retain the fixed 1/5
        // holdout partition. This choice precedes all new physical outcomes.
        if !self.episodes.is_empty() && self.next_episode % 5 == 4 {
            self.next_episode = self.next_episode.saturating_add(1);
        }
        self.last_workload = None; // no live episode or live process across restart
        forecasts.restore_historical_priors();
        self.forecasts = forecasts;
        self.investigations.restore_completed(investigations);
        let _ = self
            .technical_tasks
            .restore_terminal_history(technical_tasks);
    }
}

fn blank_snapshot(identity: UnderstandingIdentity) -> MachineUnderstandingSnapshot {
    MachineUnderstandingSnapshot {
        schema_version: SCHEMA_VERSION,
        identity,
        watermark_ns: 0,
        coverage: BTreeMap::new(),
        source_census: BTreeMap::new(),
        service_labels: Vec::new(),
        research_insights: Vec::new(),
        entities: Vec::new(),
        relations: Vec::new(),
        episodes: Vec::new(),
        changes: Vec::new(),
        projection: UnderstandingProjection::new(identity),
        self_model: SelfModelSnapshot {
            cycle_p95_ms: None,
            own_cycle_us: None,
            own_rss_bytes: None,
            own_cpu_percent: None,
            optional_work_allowed: false,
            facts_admitted: 0,
            rejects: 0,
            forecast_resolved: 0,
            predictor_evictions: 0,
            verified_benefit: None,
            research_investigations_started: 0,
            research_investigations_terminal: 0,
            research_transfer_terminal: 0,
            research_transfer_supported: 0,
            research_transfer_rejected: 0,
        },
        gaps: Vec::new(),
        forecasts: Vec::new(),
        forecast_scores: Vec::new(),
        expansions: Vec::new(),
        investigations: Vec::new(),
        research_portfolio: Default::default(),
        evolutionary_readiness: Default::default(),
        joint_resource_evidence: Default::default(),
        technical_task_evidence: Default::default(),
        scenario_priors: Vec::new(),
        recent_claims: Vec::new(),
        query_claims: Vec::new(),
        truncated_facts: false,
    }
}

fn builtin_descriptors() -> Vec<FactDescriptor> {
    let descriptors = [
        (
            DESC_PROCESS_MEMORY,
            ValueKind::Count,
            Unit::Bytes,
            0.,
            u64::MAX as f64,
            "process-rss",
        ),
        (
            DESC_PROCESS_CPU,
            ValueKind::Scalar,
            Unit::CpuPercent,
            0.,
            1600.,
            "process-cpu-percent",
        ),
        (
            DESC_PARENT,
            ValueKind::Relation,
            Unit::Relation,
            0.,
            0.,
            "process-parent",
        ),
        (
            DESC_SESSION,
            ValueKind::Count,
            Unit::Count,
            0.,
            u32::MAX as f64,
            "session-revision",
        ),
        (
            DESC_CAPABILITY,
            ValueKind::State,
            Unit::Boolean,
            0.,
            1.,
            "capability-state",
        ),
        (
            DESC_PRESSURE,
            ValueKind::Scalar,
            Unit::Fraction,
            0.,
            1.,
            "memory-pressure",
        ),
        (
            DESC_HOST_CPU_BUSY,
            ValueKind::Scalar,
            Unit::Fraction,
            0.,
            1.,
            "host-cpu-busy",
        ),
        (
            DESC_APOLLO_CYCLE,
            ValueKind::Scalar,
            Unit::Milliseconds,
            0.,
            750.,
            "apollo-cycle-p95",
        ),
        (
            DESC_APOLLO_CYCLE_ELAPSED,
            ValueKind::Scalar,
            Unit::Milliseconds,
            0.,
            120_000.,
            "apollo-cycle-completed-elapsed",
        ),
        (
            DESC_NETWORK_BYTES_PER_SEC,
            ValueKind::Scalar,
            Unit::BytesPerSecond,
            0.,
            1e15,
            "network-throughput",
        ),
        (
            DESC_DISPLAY_ATTACHED,
            ValueKind::Relation,
            Unit::Relation,
            0.,
            0.,
            "display-attached",
        ),
        (
            DESC_DISPLAY_COUNT,
            ValueKind::Count,
            Unit::Count,
            0.,
            8.,
            "active-display-count",
        ),
        (
            DESC_CONSOLE_SESSION,
            ValueKind::State,
            Unit::Boolean,
            0.,
            1.,
            "console-session-present",
        ),
        (
            DESC_LAUNCHD_RUNNING,
            ValueKind::State,
            Unit::Boolean,
            0.,
            1.,
            "launchd-service-running",
        ),
    ];
    descriptors
        .into_iter()
        .map(|(id, kind, unit, minimum, maximum, name)| FactDescriptor {
            id,
            kind,
            unit,
            minimum,
            maximum,
            ttl_ns: if id == DESC_LAUNCHD_RUNNING {
                5_000_000_000
            } else {
                10_000_000_000
            },
            name: name.into(),
        })
        .collect()
}

#[cfg(test)]
mod observational_owner_tests {
    use super::*;
    use crate::engine::cognitive_generation::{
        CognitiveGeneration, GenerationStore, FEATURE_SCHEMA_VERSION,
    };
    use crate::engine::world_state::WorldIdentity;

    fn identity(revision: u64) -> UnderstandingIdentity {
        UnderstandingIdentity::new(WorldIdentity {
            daemon_epoch: 987,
            revision,
            workload_id: 1,
            capability_revision: 3,
            thermal_revision: 1,
            process_revision: 1,
            session_revision: 2,
            kill_switch: false,
            sleeping: false,
        })
    }

    fn seeded() -> (
        MachineUnderstandingRuntime,
        tempfile::TempDir,
        GenerationStore,
        u64,
        u64,
    ) {
        let mut runtime = MachineUnderstandingRuntime::new(
            identity(1),
            UnderstandingOrigin {
                installation_id: 65,
                schema_version: 1,
            },
        );
        let permit = runtime
            .authorize_source(SourceId(6), 1, 1, &[DESC_PRESSURE, DESC_APOLLO_CYCLE], true)
            .unwrap();
        let now_ns = crate::engine::daemon_helpers::shared_host_monotonic_ns()
            .expect("authenticated monotonic host clock")
            .saturating_sub(1_000_000_000);
        assert!(runtime.begin_cycle(UnderstandingCycleInput {
            identity: identity(2),
            now_host_ns: now_ns,
            workload: WorkloadClass::Compiling,
            cycle_p95_ms: Some(34.0),
            optional_work_allowed: true,
        }));
        assert_eq!(
            runtime.ingest(
                &permit,
                MachineFact {
                    id: FactId(1),
                    identity: identity(2),
                    entity: EntityId(1),
                    entity_kind: EntityKind::Host,
                    descriptor: DESC_PRESSURE,
                    source: SourceId(6),
                    source_generation: 1,
                    sequence: 1,
                    observed_host_ns: now_ns,
                    expires_host_ns: now_ns + 5_000_000_000,
                    value: Some(FactValue::Scalar { value: 0.4 }),
                    quality: ObservationQuality::Direct,
                    confidence: 1.0,
                    evidence: None,
                },
                now_ns
            ),
            IngestDisposition::Inserted
        );
        // The first sample initializes the series; a second genuine, timed
        // observation is needed to issue a prospective pending forecast.
        let second_ns = now_ns + 1_000_000_000;
        assert!(runtime.begin_cycle(UnderstandingCycleInput {
            identity: identity(3),
            now_host_ns: second_ns,
            workload: WorkloadClass::Compiling,
            cycle_p95_ms: Some(34.0),
            optional_work_allowed: true,
        }));
        assert_eq!(
            runtime.ingest(
                &permit,
                MachineFact {
                    id: FactId(2),
                    identity: identity(3),
                    entity: EntityId(1),
                    entity_kind: EntityKind::Host,
                    descriptor: DESC_PRESSURE,
                    source: SourceId(6),
                    source_generation: 1,
                    sequence: 2,
                    observed_host_ns: second_ns,
                    expires_host_ns: second_ns + 5_000_000_000,
                    value: Some(FactValue::Scalar { value: 0.42 }),
                    quality: ObservationQuality::Direct,
                    confidence: 1.0,
                    evidence: None,
                },
                second_ns
            ),
            IngestDisposition::Updated
        );
        let candidate_id = runtime
            .forecasts
            .seed_synthetic_qualified_canary(EntityId(1), DESC_PRESSURE, 1)
            .unwrap();
        let directory = tempfile::tempdir().unwrap();
        let mut store = GenerationStore::open(directory.path()).unwrap();
        store
            .activate(CognitiveGeneration::new(
                GenerationId(0),
                None,
                FEATURE_SCHEMA_VERSION,
            ))
            .unwrap();
        (runtime, directory, store, candidate_id, second_ns)
    }

    #[test]
    fn live_producer_to_owner_receipt_to_projection_and_lineage_no_causal_credit() {
        use crate::engine::capability_graph::{
            CapabilityGraph, CapabilityId, CapabilityNode, CapabilityState, CapacityUnit,
        };
        use crate::engine::cognitive_runtime::{
            CognitiveRequest, CognitiveRollout, CognitiveRuntime,
        };
        use crate::engine::unified_cognitive_state::{UnifiedState, UnifiedStateInputs};
        use crate::engine::world_state::{FeatureStore, WorldStateSnapshot};
        let (mut runtime, _directory, store, candidate_id, now_ns) = seeded();
        let proposals = runtime.ready_observational_proposals(now_ns);
        assert_eq!(proposals.len(), 1);
        assert!(proposals[0]
            .witness
            .as_ref()
            .is_some_and(|permit| { permit.authenticates_proposal(&proposals[0]) }));
        assert_eq!(
            runtime
                .publish_cycle(now_ns)
                .projection
                .promoted_interval_width,
            None
        );
        let receipt = store
            .issue_observational_admission(GenerationId(0), GenerationId(0), &proposals[0], now_ns)
            .expect("committed generation owner approved bounded synthetic inference only");
        assert!(runtime.apply_observational_receipt(receipt, GenerationId(0), now_ns));
        let active = runtime.publish_cycle(now_ns);
        assert!(active.projection.promoted_interval_width.is_some());
        assert_eq!(active.self_model.verified_benefit, None);
        // Genuine local encoding and existing Core decision path. The
        // admitted representation affects only bounded uncertainty, not
        // RootAction issuance, causal Gold, AIS or mutation authority.
        let world = WorldStateSnapshot::new(
            identity(3).world,
            3,
            FeatureStore::try_new(1, Vec::new()).unwrap(),
        )
        .unwrap();
        let capabilities = CapabilityGraph::try_new(
            3,
            "machine-understanding-owner-test",
            vec![CapabilityNode::capacity(
                CapabilityId::CpuInteractive,
                CapabilityState::Verified,
                Some(4),
                CapacityUnit::Workers,
            )],
        )
        .unwrap();
        let unified = UnifiedState::encode(
            &world,
            &capabilities,
            UnifiedStateInputs {
                generation: GenerationId(0),
                understanding: Some(active.projection.clone()),
                ..UnifiedStateInputs::default()
            },
        )
        .unwrap();
        assert_eq!(
            unified
                .machine_understanding()
                .unwrap()
                .promoted_interval_width,
            active.projection.promoted_interval_width
        );
        let decision = CognitiveRuntime::new(CognitiveRollout::Active).decide(CognitiveRequest {
            state: Some(unified),
            ..CognitiveRequest::default()
        });
        assert!(decision
            .plan
            .as_ref()
            .is_none_or(|plan| plan.decisions.is_empty()));
        assert_eq!(decision.status.machine_understanding_seen, 1);
        assert_eq!(decision.status.effects, 0);
        let lineage = active
            .answer_at(
                UnderstandingQuery::ExplainExpansion { candidate_id },
                now_ns,
            )
            .expansion_lineage
            .unwrap();
        assert_eq!(lineage.admitted_rsi_generation, Some(0));
        assert_eq!(
            lineage.stage,
            super::super::forecast::ExpansionStage::Active
        );
        assert!(!lineage.causal_verified);
        assert_eq!(lineage.source, SourceId(6));
        // Rollback or RSI parent change removes all operational influence,
        // but retains a bounded retired diagnostic for explanation.
        assert!(runtime.reconcile_observational_owner(GenerationId(1)));
        let rolled = runtime.publish_cycle(now_ns.saturating_add(1));
        assert_eq!(rolled.projection.promoted_interval_width, None);
        let after = rolled
            .answer_at(
                UnderstandingQuery::ExplainExpansion { candidate_id },
                now_ns.saturating_add(1),
            )
            .expansion_lineage
            .unwrap();
        assert_eq!(after.stage, super::super::forecast::ExpansionStage::Retired);
        assert_eq!(after.admitted_rsi_generation, None);
        assert!(!after.causal_verified);
    }

    #[test]
    fn thermal_boundary_censors_pending_and_revokes_canary_and_active_without_new_direct_support() {
        for admitted in [false, true] {
            let (mut runtime, _directory, store, candidate_id, now_ns) = seeded();
            let proposal = runtime.ready_observational_proposals(now_ns).remove(0);
            let old_receipt = store
                .issue_observational_admission(GenerationId(0), GenerationId(0), &proposal, now_ns)
                .expect("pre-thermal candidate has an actual owner receipt");
            if admitted {
                let accepted = store
                    .issue_observational_admission(
                        GenerationId(0),
                        GenerationId(0),
                        &proposal,
                        now_ns,
                    )
                    .expect("independent admission receipt for active case");
                assert!(runtime.apply_observational_receipt(accepted, GenerationId(0), now_ns));
                assert!(runtime
                    .publish_cycle(now_ns)
                    .projection
                    .promoted_interval_width
                    .is_some());
            }
            let mut changed = identity(4);
            changed.world.thermal_revision = 2;
            assert!(runtime.begin_cycle(UnderstandingCycleInput {
                identity: changed,
                now_host_ns: now_ns + 1,
                workload: WorkloadClass::Compiling,
                cycle_p95_ms: Some(34.0),
                optional_work_allowed: true,
            }));
            assert!(runtime.ready_observational_proposals(now_ns + 1).is_empty());
            assert!(!runtime.apply_observational_receipt(old_receipt, GenerationId(0), now_ns + 1));
            let after = runtime.publish_cycle(now_ns + 1);
            assert_eq!(after.projection.promoted_interval_width, None);
            assert!(
                after.forecasts.is_empty(),
                "old thermal pending must be censored"
            );
            let lineage = after
                .answer_at(
                    UnderstandingQuery::ExplainExpansion { candidate_id },
                    now_ns + 1,
                )
                .expansion_lineage
                .unwrap();
            assert_eq!(
                lineage.stage,
                super::super::forecast::ExpansionStage::Shadow
            );
            assert_eq!(lineage.admitted_rsi_generation, None);
            assert!(!lineage.causal_verified);
            // A post-thermal physically new Direct fact can refresh the
            // descriptive model but cannot inherit the former holdout/canary.
            let permit = runtime.producers.get(&SourceId(6)).unwrap().clone();
            let fact = MachineFact {
                id: FactId(3),
                identity: changed,
                entity: EntityId(1),
                entity_kind: EntityKind::Host,
                descriptor: DESC_PRESSURE,
                source: SourceId(6),
                source_generation: 1,
                sequence: 3,
                observed_host_ns: now_ns + 2,
                expires_host_ns: now_ns + 5_000_000_002,
                value: Some(FactValue::Scalar { value: 0.41 }),
                quality: ObservationQuality::Direct,
                confidence: 1.0,
                evidence: None,
            };
            let mut stale_physical = fact.clone();
            stale_physical.observed_host_ns = now_ns;
            assert_eq!(
                runtime.ingest(
                    &ProducerPermit(Arc::clone(&permit)),
                    stale_physical,
                    now_ns + 2,
                ),
                IngestDisposition::IdentityRejected,
                "an old physical VM read cannot be relabelled with the new thermal scope"
            );
            let mut foreign_thermal = fact.clone();
            foreign_thermal.identity = identity(3);
            assert_eq!(
                runtime.ingest(
                    &ProducerPermit(Arc::clone(&permit)),
                    foreign_thermal,
                    now_ns + 2,
                ),
                IngestDisposition::IdentityRejected,
                "an old-thermal Direct producer cannot qualify the new regime"
            );
            assert!(matches!(
                runtime.ingest(&ProducerPermit(permit), fact, now_ns + 2),
                IngestDisposition::Inserted | IngestDisposition::Updated
            ));
            assert!(runtime.ready_observational_proposals(now_ns + 2).is_empty());
        }
    }

    #[test]
    fn r54_owner_admitted_interval_stays_in_exact_workload_scope_after_new_direct_fact() {
        let (mut runtime, _directory, store, _, now_ns) = seeded();
        let proposal = runtime.ready_observational_proposals(now_ns).remove(0);
        let receipt = store
            .issue_observational_admission(GenerationId(0), GenerationId(0), &proposal, now_ns)
            .unwrap();
        assert!(runtime.apply_observational_receipt(receipt, GenerationId(0), now_ns));
        assert!(runtime
            .publish_cycle(now_ns)
            .projection
            .promoted_interval_width
            .is_some());
        let permit = ProducerPermit(Arc::clone(runtime.producers.get(&SourceId(6)).unwrap()));
        let mut other = identity(4);
        other.world.workload_id = 22;
        let at_other = now_ns + 100_000_000;
        assert!(runtime.begin_cycle(UnderstandingCycleInput {
            identity: other,
            now_host_ns: at_other,
            workload: WorkloadClass::Compiling,
            cycle_p95_ms: Some(34.0),
            optional_work_allowed: true,
        }));
        assert!(matches!(
            runtime.ingest(
                &permit,
                MachineFact {
                    id: FactId(3),
                    identity: other,
                    entity: EntityId(1),
                    entity_kind: EntityKind::Host,
                    descriptor: DESC_PRESSURE,
                    source: SourceId(6),
                    source_generation: 1,
                    sequence: 3,
                    observed_host_ns: at_other,
                    expires_host_ns: at_other + 5_000_000_000,
                    value: Some(FactValue::Scalar { value: 0.44 }),
                    quality: ObservationQuality::Direct,
                    confidence: 1.0,
                    evidence: None,
                },
                at_other
            ),
            IngestDisposition::Inserted | IngestDisposition::Updated
        ));
        let foreign_workload = runtime.publish_cycle(at_other);
        assert!(foreign_workload
            .forecasts
            .iter()
            .any(|f| f.issued_identity.world.workload_id == 22));
        assert_eq!(
            foreign_workload.projection.promoted_interval_width, None,
            "the prior owner receipt is not a grant for another workload hash"
        );
        assert_eq!(foreign_workload.self_model.verified_benefit, None);

        let home = identity(5);
        let back_at = at_other + 100_000_000;
        assert!(runtime.begin_cycle(UnderstandingCycleInput {
            identity: home,
            now_host_ns: back_at,
            workload: WorkloadClass::Compiling,
            cycle_p95_ms: Some(34.0),
            optional_work_allowed: true,
        }));
        assert!(matches!(
            runtime.ingest(
                &permit,
                MachineFact {
                    id: FactId(4),
                    identity: home,
                    entity: EntityId(1),
                    entity_kind: EntityKind::Host,
                    descriptor: DESC_PRESSURE,
                    source: SourceId(6),
                    source_generation: 1,
                    sequence: 4,
                    observed_host_ns: back_at,
                    expires_host_ns: back_at + 5_000_000_000,
                    value: Some(FactValue::Scalar { value: 0.45 }),
                    quality: ObservationQuality::Direct,
                    confidence: 1.0,
                    evidence: None,
                },
                back_at
            ),
            IngestDisposition::Inserted | IngestDisposition::Updated
        ));
        let home_again = runtime.publish_cycle(back_at);
        assert!(home_again.projection.promoted_interval_width.is_some());
        assert_eq!(home_again.self_model.verified_benefit, None);
    }

    #[test]
    fn receipt_cannot_be_replayed_after_source_revocation_even_if_owner_unchanged() {
        let (mut runtime, _directory, store, _, now_ns) = seeded();
        let proposals = runtime.ready_observational_proposals(now_ns);
        let receipt = store
            .issue_observational_admission(GenerationId(0), GenerationId(0), &proposals[0], now_ns)
            .unwrap();
        runtime.revoke_source(SourceId(6));
        assert!(runtime.ready_observational_proposals(now_ns).is_empty());
        assert!(!runtime.apply_observational_receipt(receipt, GenerationId(0), now_ns));
        assert_eq!(
            runtime
                .publish_cycle(now_ns)
                .projection
                .promoted_interval_width,
            None
        );
    }

    #[test]
    fn r28b_old_workload_direct_cannot_witness_new_workload_owner_admission() {
        let (mut runtime, _directory, store, _candidate, at_a) = seeded();
        let proposal = runtime.ready_observational_proposals(at_a).remove(0);
        let previously_issued = store
            .issue_observational_admission(GenerationId(0), GenerationId(0), &proposal, at_a)
            .unwrap();
        let mut world_b = runtime.identity;
        world_b.world.revision += 1;
        world_b.world.workload_id = 22;
        let at_b = at_a + 100_000_000;
        assert!(runtime.begin_cycle(UnderstandingCycleInput {
            identity: world_b,
            now_host_ns: at_b,
            workload: WorkloadClass::Media,
            cycle_p95_ms: Some(34.0),
            optional_work_allowed: true,
        }));
        assert!(runtime.ready_observational_proposals(at_b).is_empty());
        assert!(!runtime.apply_observational_receipt(previously_issued, GenerationId(0), at_b,));
        assert_eq!(
            runtime
                .publish_cycle(at_b)
                .projection
                .promoted_interval_width,
            None
        );
    }

    #[test]
    fn g09_g12_unavailable_series_with_live_sibling_denies_new_and_prior_owner_receipts() {
        let (mut runtime, _directory, store, candidate_id, now_ns) = seeded();
        let proposal = runtime
            .ready_observational_proposals(now_ns)
            .into_iter()
            .find(|proposal| proposal.candidate.id == candidate_id)
            .expect("qualified test-only A canary with direct support");
        let previously_issued = store
            .issue_observational_admission(GenerationId(0), GenerationId(0), &proposal, now_ns)
            .expect("previously valid test-only owner receipt");
        let permit = ProducerPermit(Arc::clone(runtime.producers.get(&SourceId(6)).unwrap()));
        let lost_at = now_ns + 100_000_000;
        assert_eq!(
            runtime.ingest(
                &permit,
                MachineFact {
                    id: FactId(3),
                    identity: identity(3),
                    entity: EntityId(1),
                    entity_kind: EntityKind::Host,
                    descriptor: DESC_PRESSURE,
                    source: SourceId(6),
                    source_generation: 1,
                    sequence: 3,
                    observed_host_ns: lost_at,
                    expires_host_ns: lost_at + 5_000_000_000,
                    value: None,
                    quality: ObservationQuality::Unavailable,
                    confidence: 1.0,
                    evidence: None,
                },
                lost_at
            ),
            IngestDisposition::Updated
        );
        // Same authenticated SourceId still produces a healthy but DISTINCT
        // descriptor B, so the coarse source status becomes Verified again.
        let sibling_at = lost_at + 100_000_000;
        assert_eq!(
            runtime.ingest(
                &permit,
                MachineFact {
                    id: FactId(4),
                    identity: identity(3),
                    entity: EntityId(2),
                    entity_kind: EntityKind::ApolloComponent,
                    descriptor: DESC_APOLLO_CYCLE,
                    source: SourceId(6),
                    source_generation: 1,
                    sequence: 4,
                    observed_host_ns: sibling_at,
                    expires_host_ns: sibling_at + 5_000_000_000,
                    value: Some(FactValue::Scalar { value: 34.0 }),
                    quality: ObservationQuality::Direct,
                    confidence: 1.0,
                    evidence: None,
                },
                sibling_at
            ),
            IngestDisposition::Inserted
        );
        assert_eq!(
            runtime.source_status.get(&SourceId(6)),
            Some(&SourceStatus::Verified)
        );
        // Same-cycle TOCTOU: we have NOT begun a new world cycle yet. Prior A
        // Canary history cannot be proposed or activated using B's direct fact.
        assert!(runtime.ready_observational_proposals(sibling_at).is_empty());
        assert!(!runtime.apply_observational_receipt(
            previously_issued,
            GenerationId(0),
            sibling_at
        ));
        let next_at = sibling_at + 100_000_000;
        let snapshot = runtime.advance(UnderstandingCycleInput {
            identity: identity(4),
            now_host_ns: next_at,
            workload: WorkloadClass::Compiling,
            cycle_p95_ms: Some(34.0),
            optional_work_allowed: true,
        });
        assert_eq!(
            snapshot.coverage.get(&SourceId(6)),
            Some(&SourceStatus::Verified)
        );
        assert!(snapshot
            .query_claims
            .iter()
            .any(|claim| claim.entity == Some(EntityId(2))
                && claim.descriptor == Some(DESC_APOLLO_CYCLE)
                && claim.quality == ObservationQuality::Direct));
        let lineage = snapshot
            .answer_at(
                UnderstandingQuery::ExplainExpansion { candidate_id },
                next_at,
            )
            .expansion_lineage
            .expect("A candidate stays inspectable after parking");
        assert_eq!(
            lineage.stage,
            super::super::forecast::ExpansionStage::Shadow
        );
        assert!(!lineage.ready_for_authority);
        assert!(runtime.ready_observational_proposals(next_at).is_empty());
    }

    #[test]
    fn active_inference_loses_authority_after_silent_ttl_and_same_permit_resume() {
        let (mut runtime, _directory, store, candidate_id, now_ns) = seeded();
        let proposal = runtime.ready_observational_proposals(now_ns).remove(0);
        let receipt = store
            .issue_observational_admission(GenerationId(0), GenerationId(0), &proposal, now_ns)
            .unwrap();
        assert!(runtime.apply_observational_receipt(receipt, GenerationId(0), now_ns));
        assert!(runtime
            .publish_cycle(now_ns)
            .projection
            .promoted_interval_width
            .is_some());
        let permit = ProducerPermit(Arc::clone(runtime.producers.get(&SourceId(6)).unwrap()));
        let after_silence = now_ns + 6_000_000_000;
        let stale = runtime.advance(UnderstandingCycleInput {
            identity: identity(4),
            now_host_ns: after_silence,
            workload: WorkloadClass::Compiling,
            cycle_p95_ms: Some(34.0),
            optional_work_allowed: true,
        });
        assert_eq!(stale.coverage.get(&SourceId(6)), Some(&SourceStatus::Stale));
        assert_eq!(stale.projection.promoted_interval_width, None);
        let parked = stale
            .answer_at(
                UnderstandingQuery::ExplainExpansion { candidate_id },
                after_silence,
            )
            .expansion_lineage
            .unwrap();
        assert_eq!(parked.stage, super::super::forecast::ExpansionStage::Shadow);
        assert!(!parked.ready_for_authority);
        assert_eq!(parked.admitted_rsi_generation, None);
        assert_eq!(
            runtime.ingest(
                &permit,
                MachineFact {
                    id: FactId(3),
                    identity: identity(4),
                    entity: EntityId(1),
                    entity_kind: EntityKind::Host,
                    descriptor: DESC_PRESSURE,
                    source: SourceId(6),
                    source_generation: 1,
                    sequence: 3,
                    observed_host_ns: after_silence,
                    expires_host_ns: after_silence + 5_000_000_000,
                    value: Some(FactValue::Scalar { value: 0.48 }),
                    quality: ObservationQuality::Direct,
                    confidence: 1.0,
                    evidence: None,
                },
                after_silence
            ),
            IngestDisposition::Inserted
        );
        let resumed = runtime.publish_cycle(after_silence);
        assert_eq!(resumed.projection.promoted_interval_width, None);
        assert!(runtime
            .ready_observational_proposals(after_silence)
            .is_empty());
    }

    #[test]
    fn expired_pressure_series_cannot_resume_active_with_live_cycle_sibling() {
        let (mut runtime, _directory, store, candidate_id, now_ns) = seeded();
        let proposal = runtime.ready_observational_proposals(now_ns).remove(0);
        let receipt = store
            .issue_observational_admission(GenerationId(0), GenerationId(0), &proposal, now_ns)
            .unwrap();
        assert!(runtime.apply_observational_receipt(receipt, GenerationId(0), now_ns));
        assert!(runtime
            .publish_cycle(now_ns)
            .projection
            .promoted_interval_width
            .is_some());

        let permit = ProducerPermit(Arc::clone(runtime.producers.get(&SourceId(6)).unwrap()));
        // Exactly the daemon's production split: the cycle metric still
        // arrives, but pressure freshness is lost for longer than its TTL.
        let sibling_ns = now_ns + 2_000_000_000;
        assert!(runtime.begin_cycle(UnderstandingCycleInput {
            identity: identity(4),
            now_host_ns: sibling_ns,
            workload: WorkloadClass::Compiling,
            cycle_p95_ms: Some(34.0),
            optional_work_allowed: true,
        }));
        assert_eq!(
            runtime.ingest(
                &permit,
                MachineFact {
                    id: FactId(3),
                    identity: identity(4),
                    entity: EntityId(1),
                    entity_kind: EntityKind::Host,
                    descriptor: DESC_APOLLO_CYCLE,
                    source: SourceId(6),
                    source_generation: 1,
                    sequence: 3,
                    observed_host_ns: sibling_ns,
                    expires_host_ns: sibling_ns + 10_000_000_000,
                    value: Some(FactValue::Scalar { value: 34.0 }),
                    quality: ObservationQuality::Direct,
                    confidence: 1.0,
                    evidence: None,
                },
                sibling_ns
            ),
            IngestDisposition::Inserted
        );

        let after_pressure_ttl = now_ns + 6_000_000_000;
        let snapshot = runtime.advance(UnderstandingCycleInput {
            identity: identity(5),
            now_host_ns: after_pressure_ttl,
            workload: WorkloadClass::Compiling,
            cycle_p95_ms: Some(34.0),
            optional_work_allowed: true,
        });
        assert_eq!(
            snapshot.coverage.get(&SourceId(6)),
            Some(&SourceStatus::Verified)
        );
        assert!(snapshot
            .entities
            .iter()
            .any(|entity| entity.id == EntityId(1)));
        assert_eq!(snapshot.projection.promoted_interval_width, None);
        let lineage = snapshot
            .answer_at(
                UnderstandingQuery::ExplainExpansion { candidate_id },
                after_pressure_ttl,
            )
            .expansion_lineage
            .unwrap();
        assert_eq!(
            lineage.stage,
            super::super::forecast::ExpansionStage::Shadow
        );
        assert!(!lineage.ready_for_authority);
        assert_eq!(lineage.admitted_rsi_generation, None);

        // Reappearance under the SAME still-authorized SourceId/generation
        // cannot revive the old owner receipt or its consultative influence.
        assert_eq!(
            runtime.ingest(
                &permit,
                MachineFact {
                    id: FactId(4),
                    identity: identity(5),
                    entity: EntityId(1),
                    entity_kind: EntityKind::Host,
                    descriptor: DESC_PRESSURE,
                    source: SourceId(6),
                    source_generation: 1,
                    sequence: 4,
                    observed_host_ns: after_pressure_ttl,
                    expires_host_ns: after_pressure_ttl + 5_000_000_000,
                    value: Some(FactValue::Scalar { value: 0.48 }),
                    quality: ObservationQuality::Direct,
                    confidence: 1.0,
                    evidence: None,
                },
                after_pressure_ttl
            ),
            IngestDisposition::Inserted
        );
        let resumed = runtime.publish_cycle(after_pressure_ttl);
        assert_eq!(resumed.projection.promoted_interval_width, None);
        assert!(runtime
            .ready_observational_proposals(after_pressure_ttl)
            .is_empty());
    }

    #[test]
    fn bounded_research_result_links_to_exact_live_fact_without_minting_authority() {
        use super::super::declarative::{ExpansionManifest, NumericSample, Transform};
        let (mut runtime, _directory, _store, _, now_ns) = seeded();
        let completion = ResearchCompletion {
            id: 22,
            entity: EntityId(1),
            source_fact: FactId(2),
            source_sequence: 2,
            issued_ns: now_ns,
            manifest: ExpansionManifest {
                schema_version: 1,
                source: SourceId(6),
                inputs: vec![DESC_PRESSURE],
                operations: vec![
                    Transform::Input { index: 0 },
                    Transform::CompareAbove {
                        node: 0,
                        threshold: 0.30,
                    },
                ],
                output: 1,
                budget_us: 50,
            },
            identity: identity(3),
            source: SourceId(6),
            source_generation: 1,
            terminal: ResearchTerminal::Completed,
            result: Some(NumericSample {
                value: 1.0,
                unit: Unit::Boolean,
            }),
            elapsed_us: 4,
        };
        let mut forged = completion.clone();
        forged.source_fact = FactId(1);
        assert!(!runtime.record_research_completion(forged, now_ns));
        assert!(runtime.record_research_completion(completion, now_ns));
        let snapshot = runtime.publish_cycle(now_ns);
        assert_eq!(snapshot.research_insights.len(), 1);
        let insight = &snapshot.research_insights[0];
        assert_eq!(insight.source_fact, FactId(2));
        assert_eq!(insight.unit, Unit::Boolean);
        assert_eq!(insight.knowledge, KnowledgeClass::Simulated);
        assert!(!insight.admitted && !insight.causal_verified);
        assert_eq!(snapshot.projection.promoted_interval_width, None);
        assert_eq!(snapshot.self_model.verified_benefit, None);
        runtime.record_own_cycle_us(5_000, now_ns);
        runtime.record_own_resources(Some(12_345), Some(2.0), now_ns);
        let later = now_ns + 1_200_000_000;
        let owner_only = runtime.publish_owner_only(later, now_ns);
        assert_eq!(owner_only.watermark_ns, now_ns);
        assert_eq!(owner_only.self_model.own_cycle_us, None);
        assert_eq!(owner_only.self_model.own_rss_bytes, None);
        assert_eq!(
            owner_only.evolutionary_readiness.cost.research_job_wall_us,
            Some(4)
        );
        assert_eq!(
            owner_only
                .evolutionary_readiness
                .cost
                .research_job_observed_host_ns,
            Some(now_ns)
        );
        let reply = owner_only.answer_at(UnderstandingQuery::ExplainSelf, later);
        assert_eq!(
            reply.evolutionary_readiness.cost.research_job_wall_us,
            Some(4)
        );
        assert_eq!(reply.evolutionary_readiness.cost.own_cycle_us, None);
        assert!(!reply.evolutionary_readiness.causal_benefit_verified);
        let stale = snapshot.answer_at(UnderstandingQuery::KnowledgeGaps, now_ns + 6_000_000_000);
        assert!(stale.research_insights.is_empty());
        runtime.revoke_source(SourceId(6));
        assert!(runtime
            .publish_owner_only(later + 1, now_ns)
            .research_insights
            .is_empty());
    }

    #[test]
    fn source6_ttl_retirement_persists_censorship_without_reusing_live_cpu_outcome() {
        let mut runtime = MachineUnderstandingRuntime::new(
            identity(1),
            UnderstandingOrigin {
                installation_id: 65,
                schema_version: 1,
            },
        );
        let permit = runtime
            .authorize_source(
                SourceId(6),
                1,
                1,
                &[DESC_PRESSURE, DESC_HOST_CPU_BUSY],
                true,
            )
            .expect("native host descriptor permit");
        let pressure = DESC_PRESSURE;
        let cpu = DESC_HOST_CPU_BUSY;
        // The owner established its workload episode BEFORE the collector
        // acquired these physically stamped samples. A sample preceding the
        // episode itself must never bootstrap a prospective model.
        assert!(runtime.begin_cycle(UnderstandingCycleInput {
            identity: identity(1),
            now_host_ns: 99_000_000_000,
            workload: WorkloadClass::Compiling,
            cycle_p95_ms: None,
            optional_work_allowed: true,
        }));

        for (seq, physical, descriptor) in [
            (1, 100_000_000_000, pressure),
            (2, 100_500_000_000, pressure),
            (3, 104_000_000_000, cpu),
            (4, 104_500_000_000, cpu),
        ] {
            // The native collector's original physical timestamp precedes
            // its owner delivery; no sample may be shifted to match a target.
            let arrival = physical + 450_000_000;
            let scope = identity(seq + 1);
            assert!(runtime.begin_cycle(UnderstandingCycleInput {
                identity: scope,
                now_host_ns: arrival,
                workload: WorkloadClass::Compiling,
                cycle_p95_ms: None,
                optional_work_allowed: true,
            }));
            assert!(matches!(
                runtime.ingest(
                    &permit,
                    MachineFact {
                        id: FactId(1000 + seq),
                        identity: scope,
                        entity: EntityId(1),
                        entity_kind: EntityKind::Host,
                        descriptor,
                        source: SourceId(6),
                        source_generation: 1,
                        sequence: seq,
                        observed_host_ns: physical,
                        expires_host_ns: physical + 5_000_000_000,
                        value: Some(FactValue::Scalar {
                            value: 0.30 + seq as f64 / 100.0,
                        }),
                        quality: ObservationQuality::Direct,
                        confidence: 1.0,
                        evidence: None,
                    },
                    arrival,
                ),
                IngestDisposition::Inserted | IngestDisposition::Updated
            ));
        }

        let pending = runtime.publish_cycle(104_950_000_000);
        assert!(pending.forecasts.iter().any(|f| f.descriptor == pressure));
        assert!(pending.forecasts.iter().any(|f| f.descriptor == cpu));
        assert!(runtime.begin_cycle(UnderstandingCycleInput {
            identity: identity(6),
            now_host_ns: 105_500_000_000,
            workload: WorkloadClass::Compiling,
            cycle_p95_ms: None,
            optional_work_allowed: true,
        }));
        let after_pressure_ttl = runtime.publish_cycle(105_500_000_000);
        assert!(!after_pressure_ttl
            .forecasts
            .iter()
            .any(|f| f.descriptor == pressure));
        assert!(after_pressure_ttl
            .forecasts
            .iter()
            .any(|f| f.descriptor == cpu));
        // This is a checkpoint counter, not a fabricated holdout outcome.
        let persisted = serde_json::to_value(runtime.forecasts_for_checkpoint()).unwrap();
        assert_eq!(persisted["censored_total"], 1);
        assert_eq!(after_pressure_ttl.self_model.forecast_resolved, 0);

        assert!(runtime.begin_cycle(UnderstandingCycleInput {
            identity: identity(7),
            now_host_ns: 109_500_000_000,
            workload: WorkloadClass::Compiling,
            cycle_p95_ms: None,
            optional_work_allowed: true,
        }));
        let after_cpu_ttl = runtime.publish_cycle(109_500_000_000);
        assert!(after_cpu_ttl.forecasts.is_empty());
        assert_eq!(after_cpu_ttl.self_model.forecast_resolved, 0);
        let persisted = serde_json::to_value(runtime.forecasts_for_checkpoint()).unwrap();
        assert_eq!(persisted["censored_total"], 2);
        // An owner-only publication does not reissue a physical pair.
        runtime.publish_owner_only(109_600_000_000, 109_500_000_000);
        let persisted = serde_json::to_value(runtime.forecasts_for_checkpoint()).unwrap();
        assert_eq!(persisted["censored_total"], 2);
    }

    #[test]
    fn new_joint_workload_episode_requires_new_physical_pressure_and_rss_receipts() {
        let mut runtime = MachineUnderstandingRuntime::new(
            identity(1),
            UnderstandingOrigin {
                installation_id: 65,
                schema_version: 1,
            },
        );
        let pressure_permit = runtime
            .authorize_source(SourceId(6), 1, 1, &[DESC_PRESSURE], true)
            .unwrap();
        let rss_permit = runtime
            .authorize_source(SourceId(1), 1, 1, &[DESC_PROCESS_MEMORY], true)
            .unwrap();
        let process = process_instance_id_precise(987, 50, 100, 1).unwrap();
        let make = |scope: UnderstandingIdentity, source: SourceId, seq: u64, at: u64| {
            let rss = source == SourceId(1);
            MachineFact {
                id: FactId(u64::from(source.0) * 100 + seq),
                identity: scope,
                entity: if rss { process } else { EntityId(1) },
                entity_kind: if rss {
                    EntityKind::ProcessInstance
                } else {
                    EntityKind::Host
                },
                descriptor: if rss {
                    DESC_PROCESS_MEMORY
                } else {
                    DESC_PRESSURE
                },
                source,
                source_generation: 1,
                sequence: seq,
                observed_host_ns: at,
                expires_host_ns: at + 5_000_000_000,
                value: Some(if rss {
                    FactValue::Count {
                        value: 200 * 1024 * 1024,
                    }
                } else {
                    FactValue::Scalar { value: 0.4 }
                }),
                quality: ObservationQuality::Direct,
                confidence: 1.0,
                evidence: None,
            }
        };
        let start = 99_000_000_000;
        assert!(runtime.begin_cycle(UnderstandingCycleInput {
            identity: identity(1),
            now_host_ns: start,
            workload: WorkloadClass::Compiling,
            cycle_p95_ms: None,
            optional_work_allowed: true,
        }));
        assert!(runtime.begin_cycle(UnderstandingCycleInput {
            identity: identity(2),
            now_host_ns: 100_000_000_000,
            workload: WorkloadClass::Compiling,
            cycle_p95_ms: None,
            optional_work_allowed: true,
        }));
        assert!(matches!(
            runtime.ingest(
                &pressure_permit,
                make(identity(2), SourceId(6), 1, 100_000_000_000),
                100_000_000_000,
            ),
            IngestDisposition::Inserted | IngestDisposition::Updated
        ));
        // WorkloadClass changes while the outer WorldIdentity workload_id
        // remains identical; the old 500ms-live pressure is Compiling evidence.
        assert!(runtime.begin_cycle(UnderstandingCycleInput {
            identity: identity(3),
            now_host_ns: 100_200_000_000,
            workload: WorkloadClass::Idle,
            cycle_p95_ms: None,
            optional_work_allowed: true,
        }));
        assert!(matches!(
            runtime.ingest(
                &rss_permit,
                make(identity(3), SourceId(1), 1, 100_300_000_000),
                100_300_000_000,
            ),
            IngestDisposition::Inserted | IngestDisposition::Updated
        ));
        assert!(!runtime.observe_joint_resources(process, 100_300_000_000));
        assert_eq!(runtime.joint_resources.evidence().cohorts_started, 0);
        // New native VM read in the same Idle episode and an independent new
        // PID+birth RSS acquisition may seed ONE new technical pair.
        assert!(matches!(
            runtime.ingest(
                &pressure_permit,
                make(identity(3), SourceId(6), 2, 100_400_000_000),
                100_400_000_000,
            ),
            IngestDisposition::Inserted | IngestDisposition::Updated
        ));
        assert!(matches!(
            runtime.ingest(
                &rss_permit,
                make(identity(3), SourceId(1), 2, 100_450_000_000),
                100_450_000_000,
            ),
            IngestDisposition::Inserted | IngestDisposition::Updated
        ));
        assert!(runtime.observe_joint_resources(process, 100_450_000_000));
        assert_eq!(runtime.joint_resources.evidence().cohorts_started, 1);
        assert!(!runtime.observe_joint_resources(process, 100_450_000_000));
        assert_eq!(runtime.joint_resources.evidence().training_resolved, 0);
        assert_eq!(runtime.joint_resources.evidence().heldout_scored, 0);
    }

    #[test]
    fn cold_checkpoint_reserved_first_episode_bootstraps_new_epoch_direct_forecast() {
        use super::super::persistence::MachineUnderstandingCheckpoint;
        for historic_tail in [3_u64, 8] {
            let origin = UnderstandingOrigin {
                installation_id: 65,
                schema_version: 1,
            };
            let mut previous = MachineUnderstandingRuntime::new(identity(1), origin);
            for id in 1..=historic_tail {
                assert!(previous.begin_cycle(UnderstandingCycleInput {
                    identity: identity(id),
                    now_host_ns: 90_000_000_000 + id * 1_000_000_000,
                    workload: if id % 2 == 0 {
                        WorkloadClass::Idle
                    } else {
                        WorkloadClass::Compiling
                    },
                    cycle_p95_ms: None,
                    optional_work_allowed: true,
                }));
            }
            let checkpoint = MachineUnderstandingCheckpoint::capture(&previous);
            let mut live_scope = identity(1);
            live_scope.world.daemon_epoch += 1;
            let mut restored = MachineUnderstandingRuntime::new(live_scope, origin);
            checkpoint.restore_into(&mut restored).unwrap();
            assert_eq!(
                restored.historical_episodes().last().unwrap().id,
                historic_tail
            );
            let permit = restored
                .authorize_source(SourceId(6), 1, 1, &[DESC_PRESSURE], true)
                .unwrap();
            assert!(restored.begin_cycle(UnderstandingCycleInput {
                identity: live_scope,
                now_host_ns: 110_000_000_000,
                workload: WorkloadClass::Compiling,
                cycle_p95_ms: None,
                optional_work_allowed: true,
            }));
            // A new real episode is created only by begin_cycle. Its cold
            // start cannot be assigned to an evaluation-only partition when
            // it has no same-epoch trained model to evaluate.
            assert_eq!(
                restored.historical_episodes().last().unwrap().id,
                historic_tail + 2
            );
            for (seq, physical) in [120_000_000_000, 120_500_000_000, 121_500_000_000]
                .into_iter()
                .enumerate()
            {
                let seq = seq as u64 + 1;
                let mut scope = identity(seq + 1);
                scope.world.daemon_epoch = live_scope.world.daemon_epoch;
                let arrival = physical + 450_000_000;
                assert!(restored.begin_cycle(UnderstandingCycleInput {
                    identity: scope,
                    now_host_ns: arrival,
                    workload: WorkloadClass::Compiling,
                    cycle_p95_ms: None,
                    optional_work_allowed: true,
                }));
                assert!(matches!(
                    restored.ingest(
                        &permit,
                        MachineFact {
                            id: FactId(seq),
                            identity: scope,
                            entity: EntityId(1),
                            entity_kind: EntityKind::Host,
                            descriptor: DESC_PRESSURE,
                            source: SourceId(6),
                            source_generation: 1,
                            sequence: seq,
                            observed_host_ns: physical,
                            expires_host_ns: physical + 5_000_000_000,
                            value: Some(FactValue::Scalar {
                                value: 0.4 + seq as f64 * 0.01,
                            }),
                            quality: ObservationQuality::Direct,
                            confidence: 1.0,
                            evidence: None,
                        },
                        arrival,
                    ),
                    IngestDisposition::Inserted | IngestDisposition::Updated
                ));
                if seq == 2 {
                    let snapshot = restored.publish_cycle(arrival);
                    assert_eq!(
                        snapshot.forecasts.len(),
                        1,
                        "forecast must be issued before next physical acquisition"
                    );
                    assert!(snapshot.forecasts[0].issued_ns < 121_500_000_000);
                }
            }
            let snapshot = restored.publish_cycle(121_950_000_000);
            assert_eq!(snapshot.self_model.forecast_resolved, 1);
            assert_eq!(restored.forecasts.scores()[0].independent_holdout, 0);
            // Replay/history cannot make a second prospective result.
            let before = restored.forecasts.scores()[0].resolved;
            let saved = MachineUnderstandingCheckpoint::capture(&restored);
            let mut another = MachineUnderstandingRuntime::new(live_scope, origin);
            saved.restore_into(&mut another).unwrap();
            assert_eq!(before, 1);
            assert!(
                another.forecasts.scores().is_empty(),
                "retired producer has no current score authority"
            );
            assert!(another.forecasts.forecasts(122_000_000_000).is_empty());
        }
    }

    #[test]
    fn checkpoint_rejects_reused_out_of_order_or_exhausted_episode_ids_before_replay() {
        use super::super::persistence::{MachineUnderstandingCheckpoint, UnderstandingStore};
        let origin = UnderstandingOrigin {
            installation_id: 65,
            schema_version: 1,
        };
        let source = MachineUnderstandingRuntime::new(identity(1), origin);
        let base = MachineUnderstandingCheckpoint::capture(&source);
        let summary = |id| EpisodeSummary {
            id,
            workload: WorkloadClass::Compiling,
            began_ns: 90_000_000_000,
            ended_ns: 90_100_000_000,
            world_revision: 1,
        };
        let dir = tempfile::tempdir().unwrap();
        let store = UnderstandingStore::new(dir.path());
        for ids in [
            vec![0],
            vec![3, 3],
            vec![5, 3],
            vec![u64::MAX - 2],
            vec![u64::MAX - 1],
            vec![u64::MAX],
        ] {
            let mut invalid = base.clone();
            invalid.episodes = ids.into_iter().map(summary).collect();
            let mut current = MachineUnderstandingRuntime::new(identity(1), origin);
            assert!(invalid.clone().restore_into(&mut current).is_err());
            assert!(current.historical_episodes().is_empty());
            assert!(store.save_checkpoint(invalid).is_err());
        }
        let mut valid = base;
        valid.episodes = vec![summary(3), summary(5)];
        let mut current = MachineUnderstandingRuntime::new(identity(1), origin);
        assert!(valid.clone().restore_into(&mut current).is_ok());
        assert!(store.save_checkpoint(valid).is_ok());
        assert_eq!(store.load(origin).unwrap().unwrap().episodes.len(), 2);
    }
}

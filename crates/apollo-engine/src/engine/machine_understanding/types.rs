use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::engine::world_state::WorldIdentity;

pub const SCHEMA_VERSION: u16 = 1;
pub const MAX_NODES: usize = 2_048;
pub const MAX_RELATIONS: usize = 8_192;
pub const MAX_FACTS: usize = 8_192;
pub const MAX_DESCRIPTORS: usize = 128;
pub const MAX_EPISODES: usize = 256;
pub const MAX_GAPS: usize = 32;
pub const MAX_CANDIDATES: usize = 8;
pub const MAX_ACTIVE_CANDIDATES: usize = 16;
pub const MAX_INGEST_BATCH: usize = 32;
pub const MAX_QUERY_CLAIMS: usize = 32;

pub const DESC_PROCESS_MEMORY: DescriptorId = DescriptorId(1);
pub const DESC_PROCESS_CPU: DescriptorId = DescriptorId(2);
pub const DESC_PARENT: DescriptorId = DescriptorId(3);
pub const DESC_SESSION: DescriptorId = DescriptorId(4);
pub const DESC_CAPABILITY: DescriptorId = DescriptorId(5);
pub const DESC_PRESSURE: DescriptorId = DescriptorId(6);
pub const DESC_APOLLO_CYCLE: DescriptorId = DescriptorId(7);
pub const DESC_NETWORK_BYTES_PER_SEC: DescriptorId = DescriptorId(8);
pub const DESC_DISPLAY_ATTACHED: DescriptorId = DescriptorId(9);
pub const DESC_DISPLAY_COUNT: DescriptorId = DescriptorId(10);
pub const DESC_CONSOLE_SESSION: DescriptorId = DescriptorId(11);
pub const DESC_LAUNCHD_RUNNING: DescriptorId = DescriptorId(12);
/// Direct host-wide Mach CPU busy ratio [0,1]; distinct from per-process CPU%.
pub const DESC_HOST_CPU_BUSY: DescriptorId = DescriptorId(13);
/// Completed daemon-cycle duration, measured from one actual loop execution.
/// Intentionally distinct from the historical rolling-p95 descriptor (7):
/// persisted forecast baselines must never mix their incompatible semantics.
pub const DESC_APOLLO_CYCLE_ELAPSED: DescriptorId = DescriptorId(14);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct EntityId(pub u64);
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct FactId(pub u64);
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct SourceId(pub u16);
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct DescriptorId(pub u16);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnderstandingOrigin {
    pub installation_id: u64,
    pub schema_version: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnderstandingIdentity {
    pub world: WorldIdentity,
    pub topology_revision: u64,
    pub context_revision: u64,
    pub consent_revision: u64,
    pub understanding_generation: u64,
}

impl UnderstandingIdentity {
    pub fn new(world: WorldIdentity) -> Self {
        Self {
            world,
            topology_revision: 1,
            context_revision: 1,
            consent_revision: 1,
            understanding_generation: 1,
        }
    }
    /// Exact current authority required for live admission. Historic facts are
    /// archived separately; they do not inherit current action permissions.
    pub fn shares_live_scope(&self, other: &Self) -> bool {
        // Observations have their own TTL and producer identity. A single
        // process start, temperature change or workload switch must not erase
        // unrelated live entities. Predictive/actuation scope uses its stricter
        // dependency check separately.
        self.world.daemon_epoch == other.world.daemon_epoch
            && self.world.capability_revision == other.world.capability_revision
            && self.world.session_revision == other.world.session_revision
            && self.world.sleeping == other.world.sleeping
            && self.world.kill_switch == other.world.kill_switch
            && self.topology_revision == other.topology_revision
            && self.context_revision == other.context_revision
            && self.consent_revision == other.consent_revision
            && self.understanding_generation == other.understanding_generation
            && self.world.revision <= other.world.revision
    }
}

/// Birth time is required. The generated token is only an observation identity,
/// never an actuator target or permission to signal a PID.
pub fn process_instance_id(epoch: u64, pid: u32, birth_sec: u64) -> Option<EntityId> {
    process_instance_id_precise(epoch, pid, birth_sec, 0)
}

pub fn process_instance_id_precise(
    epoch: u64,
    pid: u32,
    birth_sec: u64,
    birth_usec: u64,
) -> Option<EntityId> {
    if epoch == 0 || birth_sec == 0 || pid == 0 {
        return None;
    }
    let mut hash = 0xcbf29ce484222325_u64;
    for byte in epoch
        .to_le_bytes()
        .into_iter()
        .chain(pid.to_le_bytes())
        .chain(birth_sec.to_le_bytes())
        .chain(birth_usec.to_le_bytes())
    {
        hash = (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3);
    }
    // Reserve distinct namespaces for process/host/device/resource entities.
    Some(EntityId(
        0x1000_0000_0000_0000 | (hash & 0x0fff_ffff_ffff_ffff),
    ))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum EntityKind {
    Host,
    Session,
    ProcessInstance,
    ServiceProcess,
    ResourcePool,
    Device,
    NetworkPath,
    ApolloComponent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RelationKind {
    ParentOf,
    UsesResource,
    AttachedTo,
    CoActiveWith,
    VerifiedDependency,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ObservationQuality {
    Direct,
    Derived,
    Proxy,
    Unavailable,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum KnowledgeClass {
    Observed,
    Associated,
    Predicted,
    Simulated,
    CausalValidated,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Unit {
    Bytes,
    BytesPerSecond,
    Fraction,
    CpuPercent,
    Milliseconds,
    Count,
    Boolean,
    Relation,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ValueKind {
    Scalar,
    Count,
    State,
    Relation,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum FactValue {
    Scalar {
        value: f64,
    },
    Count {
        value: u64,
    },
    State {
        value: u16,
    },
    Relation {
        target: EntityId,
        relation: RelationKind,
    },
}

/// Typed numeric value for *technical observational* prequential research.
/// An RSS Count is not a Scalar fact: permit numeric scoring only for the
/// authenticated per-process RSS descriptor, and only where u64->f64 is exact.
/// This never manufactures a task, host, intervention or causal outcome.
pub(super) fn prequential_direct_numeric_value(fact: &MachineFact, unit: Unit) -> Option<f64> {
    if fact.quality != ObservationQuality::Direct {
        return None;
    }
    match (
        &fact.value,
        fact.descriptor,
        fact.source,
        fact.entity_kind,
        unit,
    ) {
        (
            Some(FactValue::Count { value }),
            DESC_PROCESS_MEMORY,
            SourceId(1),
            EntityKind::ProcessInstance,
            Unit::Bytes,
        ) if *value <= (1_u64 << 53) => Some(*value as f64),
        (Some(FactValue::Scalar { value }), descriptor, _, _, _)
            if descriptor != DESC_PROCESS_MEMORY && value.is_finite() =>
        {
            Some(*value)
        }
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FactDescriptor {
    pub id: DescriptorId,
    pub kind: ValueKind,
    pub unit: Unit,
    pub minimum: f64,
    pub maximum: f64,
    pub ttl_ns: u64,
    /// Product/schema name for auditing; never user-controlled content.
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MachineFact {
    pub id: FactId,
    pub identity: UnderstandingIdentity,
    pub entity: EntityId,
    pub entity_kind: EntityKind,
    pub descriptor: DescriptorId,
    pub source: SourceId,
    pub source_generation: u64,
    pub sequence: u64,
    pub observed_host_ns: u64,
    pub expires_host_ns: u64,
    pub value: Option<FactValue>,
    pub quality: ObservationQuality,
    pub confidence: f32,
    /// Optional local evidence reference. Never self-authenticating.
    pub evidence: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum IngestDisposition {
    Inserted,
    Updated,
    Duplicate,
    OutOfOrder,
    Expired,
    CapacityRejected,
    PermissionRejected,
    IdentityRejected,
    Invalid,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SourceStatus {
    Verified,
    Partial,
    Stale,
    Disabled,
    PermissionDenied,
    ProducerSilent,
    Unsupported,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum WorkloadClass {
    Unknown,
    Idle,
    Compiling,
    Browsing,
    Media,
    Other,
}
/// Scenario names are fixed technical contexts, never arbitrary commands or
/// permissions to execute them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum UnderstandingScenario {
    OpenApplication,
    AttachDisplay,
    StartCompilation,
    ChangeNetwork,
    Rest,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ScenarioSupport {
    /// Association across distinct past workload episodes; not a measured
    /// outcome of actively opening/closing or changing anything.
    HistoricalAssociation,
    InsufficientIndependentEpisodes,
    UnsupportedSensorOrTransition,
    Stale,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScenarioEstimate {
    pub scenario: UnderstandingScenario,
    pub descriptor: DescriptorId,
    pub source: Option<SourceId>,
    pub source_generation: Option<u64>,
    pub unit: Option<Unit>,
    pub support: ScenarioSupport,
    pub knowledge: KnowledgeClass,
    pub quality: ObservationQuality,
    pub issued_ns: Option<u64>,
    pub horizon_ns: Option<u64>,
    pub persistence_baseline: Option<f64>,
    pub contextual_estimate: Option<f64>,
    pub independent_training_episodes: u64,
    pub causal_verified: bool,
}

/// Explain a representation's origin and withdrawal without implying any
/// causal Gold or permission for root action.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExpansionLineage {
    pub candidate_id: u64,
    pub entity: Option<EntityId>,
    pub descriptor: DescriptorId,
    pub source: SourceId,
    pub source_generation: u64,
    pub observational_generation: u64,
    pub admitted_rsi_generation: Option<u64>,
    pub stage: super::forecast::ExpansionStage,
    pub ready_for_authority: bool,
    pub holdout_outcomes: u64,
    pub canary_outcomes: u64,
    pub score: Option<super::forecast::ForecastScore>,
    pub source_status: Option<SourceStatus>,
    pub last_updated_ns: u64,
    pub execution_failures: u64,
    pub cost_overrun_streak: u8,
    pub causal_verified: bool,
}

impl ScenarioEstimate {
    pub fn unsupported(
        scenario: UnderstandingScenario,
        descriptor: DescriptorId,
        support: ScenarioSupport,
    ) -> Self {
        Self {
            scenario,
            descriptor,
            source: None,
            source_generation: None,
            unit: None,
            support,
            knowledge: KnowledgeClass::Simulated,
            quality: ObservationQuality::Unavailable,
            issued_ns: None,
            horizon_ns: None,
            persistence_baseline: None,
            contextual_estimate: None,
            independent_training_episodes: 0,
            causal_verified: false,
        }
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CoverageGap {
    PartialInventory,
    Unsupported,
    PermissionDenied,
    Disabled,
    ProducerSilent,
    Stale,
    SemanticUnknown,
    LowPredictiveSupport,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ProjectionCell {
    pub value: f32,
    pub unit: Unit,
    pub quality: ObservationQuality,
    pub expires_host_ns: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UnderstandingProjection {
    pub schema_version: u16,
    pub identity: UnderstandingIdentity,
    /// Eight established axes, all independently optional. A missing cell
    /// has no numeric value and never changes UnifiedState v2 slot semantics.
    pub slots: [Option<ProjectionCell>; 8],
    /// Explicit activation gate for advice consumed by existing Core gates.
    /// Ordinary interval diagnostics in slot 2 never imply promotion.
    #[serde(default)]
    pub promoted_interval_width: Option<f32>,
}

impl UnderstandingProjection {
    pub fn new(identity: UnderstandingIdentity) -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            identity,
            slots: [None; 8],
            promoted_interval_width: None,
        }
    }
    pub fn accepted_for(&self, world: WorldIdentity, now_ns: u64) -> bool {
        self.schema_version == SCHEMA_VERSION
            && self.identity.world == world
            // `all` over an empty slot set is vacuously true. An all-empty
            // projection is absence of observed machine context, not proof
            // of freshness for UnifiedState or cognitive "seen" metrics.
            && self.slots.iter().any(Option::is_some)
            && self.slots.iter().flatten().all(|cell| {
                cell.value.is_finite()
                    && (0.0..=1.0).contains(&cell.value)
                    && cell.expires_host_ns > now_ns
            })
            && self.promoted_interval_width.is_none_or(|width| {
                width.is_finite() && (0.0..=1.0).contains(&width) && self.slots[2].is_some()
            })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct EntitySummary {
    pub id: EntityId,
    pub kind: EntityKind,
    pub last_observed_ns: u64,
    pub fresh: bool,
}
/// An observed launchd label from one bootstrap namespace. Label strings are
/// strictly ASCII technical identifiers, bounded and unavailable after TTL;
/// these are NOT identities for personal session content.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceIdentitySummary {
    pub entity: EntityId,
    pub label: String,
    pub source: SourceId,
    pub source_generation: u64,
    pub observed_ns: u64,
    pub expires_ns: u64,
}
/// Derived, bounded utility research. This is diagnostic/shadow only. It is
/// not a live sensor, a predictor promotion, an action or causal evidence.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResearchInsight {
    pub research_id: u64,
    pub entity: EntityId,
    pub source_fact: FactId,
    pub source: SourceId,
    pub source_generation: u64,
    pub source_sequence: u64,
    pub manifest: super::declarative::ExpansionManifest,
    pub unit: Unit,
    pub value: f64,
    pub knowledge: KnowledgeClass,
    pub quality: ObservationQuality,
    pub evaluated_us: u64,
    pub observed_ns: u64,
    pub expires_ns: u64,
    pub admitted: bool,
    pub causal_verified: bool,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelationSummary {
    pub from: EntityId,
    pub to: EntityId,
    pub kind: RelationKind,
    pub source: SourceId,
    pub expires_host_ns: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceCensus {
    pub observed_entities: u32,
    pub expected_entities: u32,
    pub observed_at_host_ns: u64,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct EpisodeSummary {
    pub id: u64,
    pub workload: WorkloadClass,
    pub began_ns: u64,
    pub ended_ns: u64,
    pub world_revision: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ChangeKind {
    Introduced,
    Updated,
    Expired,
    Invalidated,
    Revoked,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChangeSummary {
    pub revision: u64,
    pub host_ns: u64,
    pub entity: EntityId,
    pub descriptor: DescriptorId,
    pub source: SourceId,
    pub kind: ChangeKind,
    pub previous: Option<FactValue>,
    pub current: Option<FactValue>,
}
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SelfModelSnapshot {
    pub cycle_p95_ms: Option<f32>,
    pub own_cycle_us: Option<u64>,
    pub own_rss_bytes: Option<u64>,
    pub own_cpu_percent: Option<f32>,
    pub optional_work_allowed: bool,
    pub facts_admitted: u64,
    pub rejects: u64,
    pub forecast_resolved: u64,
    pub predictor_evictions: u64,
    pub verified_benefit: Option<f32>,
    /// Observational investigations only; no causal reward or authority.
    #[serde(default)]
    pub research_investigations_started: u64,
    #[serde(default)]
    pub research_investigations_terminal: u64,
    /// Different WORKLOAD prospective holdout only; still noncausal and
    /// never part of the Core's action-utility/Gold acceptance.
    #[serde(default)]
    pub research_transfer_terminal: u64,
    #[serde(default)]
    pub research_transfer_supported: u64,
    #[serde(default)]
    pub research_transfer_rejected: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MachineUnderstandingSnapshot {
    pub schema_version: u16,
    pub identity: UnderstandingIdentity,
    pub watermark_ns: u64,
    pub coverage: BTreeMap<SourceId, SourceStatus>,
    pub source_census: BTreeMap<SourceId, SourceCensus>,
    #[serde(default)]
    pub service_labels: Vec<ServiceIdentitySummary>,
    #[serde(default)]
    pub research_insights: Vec<ResearchInsight>,
    pub entities: Vec<EntitySummary>,
    pub relations: Vec<RelationSummary>,
    pub episodes: Vec<EpisodeSummary>,
    pub changes: Vec<ChangeSummary>,
    pub projection: UnderstandingProjection,
    pub self_model: SelfModelSnapshot,
    pub gaps: Vec<CoverageGap>,
    pub forecasts: Vec<super::forecast::Forecast>,
    pub forecast_scores: Vec<super::forecast::ForecastScore>,
    pub expansions: Vec<super::forecast::ExpansionCandidate>,
    #[serde(default)]
    pub investigations: Vec<super::investigation::InvestigationSummary>,
    #[serde(default)]
    pub research_portfolio: super::portfolio::ResearchPortfolio,
    /// Exact technical resource evidence and explicit barriers to genuine
    /// independent-task learning; no live authority or task IDs.
    #[serde(default)]
    pub evolutionary_readiness: super::readiness::EvolutionaryReadiness,
    /// Same-clock Source1 RSS + Source6 pressure, technical observation ONLY.
    /// Never a user task, treatment effect, net benefit or Core authority.
    #[serde(default)]
    pub joint_resource_evidence: super::joint_resources::JointResourceEvidence,
    /// Genuine read-only utility-worker attempt receipts, **not** user tasks,
    /// independent hosts or treatment-vs-no-action experimental results.
    #[serde(default)]
    pub technical_task_evidence: super::technical_tasks::TechnicalTaskEvidence,
    #[serde(default)]
    pub scenario_priors: Vec<ScenarioEstimate>,
    /// Bounded query view copied on publication; the full map stays on the
    /// writer. This is NOT a second authority or a persistence checkpoint.
    pub recent_claims: Vec<GroundedClaim>,
    /// Bounded internal query index; the IPC layer returns at most 32 claims.
    #[serde(skip)]
    pub query_claims: Vec<GroundedClaim>,
    pub truncated_facts: bool,
}

/// Compact additive status for RuntimeMetrics/dashboard/JSON consumers.
/// Per-source facts and lineage stay behind the explicit root-scoped query.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MachineUnderstandingHealth {
    pub available: bool,
    pub schema_version: u16,
    /// Last successfully ingested technical WORLD observation, not an owner
    /// retirement/admission republish or the daemon's most recent cycle.
    #[serde(default)]
    pub model_watermark_host_ns: Option<u64>,
    /// Epoch of that admitted WORLD observation; never minted by owner-only
    /// metadata publication. The broker requires current daemon-epoch match.
    #[serde(default)]
    pub model_daemon_epoch: Option<u64>,
    pub entities: u32,
    pub relations: u32,
    pub episodes: u32,
    pub sources_verified: u16,
    pub sources_partial: u16,
    pub sources_unavailable: u16,
    pub process_observed: Option<u32>,
    pub process_expected: Option<u32>,
    /// Counts actual *local bounded scheduling opportunities*, not all OS
    /// processes or verified predictive outcomes. Excludes PID/user identity.
    #[serde(default)]
    pub process_sampling: super::sampling::ProcessSamplingStats,
    /// Aggregate nonpersonal technical prequential paired resource evidence.
    #[serde(default)]
    pub joint_resource_evidence: super::joint_resources::JointResourceEvidence,
    #[serde(default)]
    pub services_observed: Option<u32>,
    #[serde(default)]
    pub services_expected: Option<u32>,
    pub direct_descriptor_coverage: Option<f32>,
    pub forecast_pending: u16,
    pub forecast_resolved: u64,
    pub predictor_evictions: u64,
    pub expansion_candidates: u16,
    pub expansion_admitted: u16,
    /// Bounded optional investigation terminals (not validated benefit).
    #[serde(default)]
    pub research_submitted: u64,
    #[serde(default)]
    pub research_completed: u64,
    #[serde(default)]
    pub research_rejected: u64,
    #[serde(default)]
    pub research_cancelled: u64,
    pub own_cycle_us: Option<u64>,
    pub own_rss_bytes: Option<u64>,
    pub action_effect: Option<f32>,
    /// Separate technical launchd job counters; not causal or user-activity.
    #[serde(default)]
    pub technical_task_evidence: super::technical_tasks::TechnicalTaskEvidence,
}

impl MachineUnderstandingHealth {
    pub fn from_snapshot(snapshot: &MachineUnderstandingSnapshot) -> Self {
        let process_census = snapshot.source_census.get(&SourceId(1));
        Self {
            available: true,
            technical_task_evidence: snapshot.technical_task_evidence,
            schema_version: snapshot.schema_version,
            // The snapshot watermark advances even for owner-only republish.
            // This constructor cannot prove a real technical world tick.
            // Only the owner daemon with a successful tick can set provenance.
            model_watermark_host_ns: None,
            model_daemon_epoch: None,
            entities: snapshot.entities.len().min(u32::MAX as usize) as u32,
            relations: snapshot.relations.len().min(u32::MAX as usize) as u32,
            episodes: snapshot.episodes.len().min(u32::MAX as usize) as u32,
            sources_verified: snapshot
                .coverage
                .values()
                .filter(|status| **status == SourceStatus::Verified)
                .count() as u16,
            sources_partial: snapshot
                .coverage
                .values()
                .filter(|status| **status == SourceStatus::Partial)
                .count() as u16,
            sources_unavailable: snapshot
                .coverage
                .values()
                .filter(|status| !matches!(status, SourceStatus::Verified | SourceStatus::Partial))
                .count() as u16,
            process_observed: process_census.map(|c| c.observed_entities),
            process_expected: process_census.map(|c| c.expected_entities),
            process_sampling: super::sampling::ProcessSamplingStats::default(),
            joint_resource_evidence: snapshot.joint_resource_evidence.clone(),
            services_observed: snapshot
                .source_census
                .get(&SourceId(5))
                .map(|c| c.observed_entities),
            services_expected: snapshot
                .source_census
                .get(&SourceId(5))
                .map(|c| c.expected_entities),
            direct_descriptor_coverage: snapshot.projection.slots[1].map(|cell| cell.value),
            forecast_pending: snapshot.forecasts.len().min(u16::MAX as usize) as u16,
            forecast_resolved: snapshot.self_model.forecast_resolved,
            predictor_evictions: snapshot.self_model.predictor_evictions,
            expansion_candidates: snapshot.expansions.len().min(u16::MAX as usize) as u16,
            expansion_admitted: snapshot
                .expansions
                .iter()
                .filter(|candidate| candidate.stage == super::forecast::ExpansionStage::Active)
                .count() as u16,
            research_submitted: 0,
            research_completed: 0,
            research_rejected: 0,
            research_cancelled: 0,
            own_cycle_us: snapshot.self_model.own_cycle_us,
            own_rss_bytes: snapshot.self_model.own_rss_bytes,
            action_effect: snapshot.self_model.verified_benefit,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum UnderstandingQuery {
    Inventory,
    InventoryPage {
        after: Option<EntityId>,
        limit: u8,
    },
    ExplainEntity {
        entity: EntityId,
        max_hops: u8,
    },
    ExplainClaim {
        fact: FactId,
    },
    ExplainChange {
        from_revision: u64,
        to_revision: u64,
    },
    CurrentWorkflow,
    Predict {
        descriptor: DescriptorId,
    },
    Scenario {
        scenario: UnderstandingScenario,
        descriptor: DescriptorId,
    },
    ExplainExpansion {
        candidate_id: u64,
    },
    ExplainSelf,
    KnowledgeGaps,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GroundedClaim {
    pub fact: Option<FactId>,
    pub entity: Option<EntityId>,
    pub descriptor: Option<DescriptorId>,
    pub unit: Option<Unit>,
    pub knowledge: KnowledgeClass,
    pub quality: ObservationQuality,
    pub source: Option<SourceId>,
    pub source_generation: Option<u64>,
    pub source_sequence: Option<u64>,
    /// Exact issuing world workload; unknown for older/derived claims.
    #[serde(default)]
    pub workload_id: Option<u64>,
    pub confidence: Option<f32>,
    pub evidence: Option<u64>,
    pub observed_ns: u64,
    pub expires_host_ns: u64,
    pub value: Option<FactValue>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UnderstandingAnswer {
    pub identity: UnderstandingIdentity,
    pub claims: Vec<GroundedClaim>,
    pub missing: Vec<CoverageGap>,
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UnderstandingReply {
    pub answer: UnderstandingAnswer,
    pub self_model: SelfModelSnapshot,
    pub coverage: BTreeMap<SourceId, SourceStatus>,
    pub source_census: BTreeMap<SourceId, SourceCensus>,
    #[serde(default)]
    pub service_labels: Vec<ServiceIdentitySummary>,
    #[serde(default)]
    pub research_insights: Vec<ResearchInsight>,
    pub current_episode: Option<EpisodeSummary>,
    pub entities: Vec<EntitySummary>,
    pub next_cursor: Option<EntityId>,
    pub total_entities: u32,
    pub changes: Vec<ChangeSummary>,
    pub relations: Vec<RelationSummary>,
    pub forecasts: Vec<super::forecast::Forecast>,
    pub forecast_scores: Vec<super::forecast::ForecastScore>,
    pub expansions: Vec<super::forecast::ExpansionCandidate>,
    #[serde(default)]
    pub investigations: Vec<super::investigation::InvestigationSummary>,
    #[serde(default)]
    pub research_portfolio: super::portfolio::ResearchPortfolio,
    #[serde(default)]
    pub evolutionary_readiness: super::readiness::EvolutionaryReadiness,
    #[serde(default)]
    pub technical_task_evidence: super::technical_tasks::TechnicalTaskEvidence,
    #[serde(default)]
    pub scenario: Option<ScenarioEstimate>,
    #[serde(default)]
    pub expansion_lineage: Option<ExpansionLineage>,
}

impl MachineUnderstandingSnapshot {
    pub fn answer(&self, query: UnderstandingQuery) -> UnderstandingReply {
        self.answer_at(query, self.watermark_ns)
    }

    pub fn answer_at(&self, query: UnderstandingQuery, now_ns: u64) -> UnderstandingReply {
        let mut answer = UnderstandingAnswer {
            identity: self.identity,
            claims: Vec::new(),
            missing: self.gaps.clone(),
            truncated: self.truncated_facts,
        };
        let stale = now_ns == 0
            || now_ns < self.watermark_ns
            || now_ns.saturating_sub(self.watermark_ns) > 5_000_000_000;
        if stale {
            answer.missing.push(CoverageGap::Stale);
        }
        // Immutable snapshots retain historical evidence; a query inside the
        // snapshot freshness window still must respect each fact's own TTL.
        let valid_claims = self
            .query_claims
            .iter()
            .filter(|claim| {
                !stale
                    && claim.observed_ns > 0
                    && claim.observed_ns <= now_ns
                    && claim.expires_host_ns > now_ns
                    && claim.value.is_some()
                    && claim.quality != ObservationQuality::Unavailable
            })
            .collect::<Vec<_>>();
        // Query-visible readiness is a CURRENT statement, unlike a
        // candidate's historical stage/score. A sibling Direct B may keep
        // its producer Verified without ever authorizing candidate A.
        let exact_ready_witness = |candidate: &super::forecast::ExpansionCandidate| {
            candidate.entity.is_some_and(|entity| {
                valid_claims.iter().any(|claim| {
                    claim.quality == ObservationQuality::Direct
                        && claim.source == Some(candidate.manifest.source)
                        && claim.source_generation == Some(candidate.source_generation)
                        && claim.entity == Some(entity)
                        && claim.descriptor == Some(candidate.descriptor)
                })
            })
        };
        let live_entity_ids = valid_claims
            .iter()
            .filter_map(|claim| claim.entity)
            .collect::<std::collections::BTreeSet<_>>();
        let live_entities = self
            .entities
            .iter()
            .filter(|entity| live_entity_ids.contains(&entity.id))
            .copied()
            .collect::<Vec<_>>();
        let live_direct = valid_claims
            .iter()
            .filter(|claim| claim.quality == ObservationQuality::Direct)
            .filter_map(|claim| claim.source.zip(claim.entity))
            .fold(
                BTreeMap::<SourceId, std::collections::BTreeSet<EntityId>>::new(),
                |mut sources, (source, entity)| {
                    sources.entry(source).or_default().insert(entity);
                    sources
                },
            );
        let mut coverage = self.coverage.clone();
        for (source, status) in &mut coverage {
            if matches!(status, SourceStatus::Verified | SourceStatus::Partial)
                && !live_direct.contains_key(source)
            {
                *status = SourceStatus::Stale;
            }
        }
        // A dated census is never re-sampled by answering a query. It can
        // only lose counted Direct entities as their original TTL expires.
        let kinds = self
            .entities
            .iter()
            .map(|entity| (entity.id, entity.kind))
            .collect::<BTreeMap<_, _>>();
        let source_census = self
            .source_census
            .iter()
            .filter_map(|(&source, census)| {
                let ttl_ns = if source == SourceId(5) {
                    35_000_000_000
                } else {
                    10_000_000_000
                };
                if stale
                    || census.observed_at_host_ns == 0
                    || census.observed_at_host_ns > now_ns
                    || now_ns.saturating_sub(census.observed_at_host_ns) > ttl_ns
                {
                    if matches!(
                        coverage.get(&source),
                        Some(SourceStatus::Verified | SourceStatus::Partial)
                    ) {
                        coverage.insert(source, SourceStatus::Stale);
                    }
                    return None;
                }
                let expected_kind = if source == SourceId(5) {
                    EntityKind::ServiceProcess
                } else {
                    EntityKind::ProcessInstance
                };
                let observed = live_direct.get(&source).map_or(0, |entities| {
                    entities
                        .iter()
                        .filter(|entity| kinds.get(entity) == Some(&expected_kind))
                        .count()
                });
                Some((
                    source,
                    SourceCensus {
                        observed_entities: observed.min(census.observed_entities as usize) as u32,
                        expected_entities: census.expected_entities,
                        observed_at_host_ns: census.observed_at_host_ns,
                    },
                ))
            })
            .collect::<BTreeMap<_, _>>();
        if coverage
            .values()
            .any(|status| *status == SourceStatus::Stale)
            && !answer.missing.contains(&CoverageGap::Stale)
        {
            answer.missing.push(CoverageGap::Stale);
        }
        // An edge is current only when its original relation fact and both
        // endpoints are live. Cached relations cannot preserve dead entities.
        let live_relation_kinds = valid_claims
            .iter()
            .filter_map(|claim| {
                let (Some(source), Some(from), Some(FactValue::Relation { target, relation })) =
                    (claim.source, claim.entity, claim.value.as_ref())
                else {
                    return None;
                };
                Some(((source, from, *target), *relation))
            })
            .fold(
                BTreeMap::<(SourceId, EntityId, EntityId), Vec<RelationKind>>::new(),
                |mut edges, (key, kind)| {
                    edges.entry(key).or_default().push(kind);
                    edges
                },
            );
        let live_relations = self
            .relations
            .iter()
            .filter(|relation| {
                !stale
                    && relation.expires_host_ns > now_ns
                    && live_entity_ids.contains(&relation.from)
                    && live_entity_ids.contains(&relation.to)
                    && live_relation_kinds
                        .get(&(relation.source, relation.from, relation.to))
                        .is_some_and(|kinds| kinds.contains(&relation.kind))
            })
            .collect::<Vec<_>>();
        let mut changes = Vec::new();
        let mut relations = Vec::new();
        let mut entities = Vec::new();
        let mut next_cursor = None;
        let mut scenario_reply = None;
        let mut expansion_lineage = None;
        match query {
            UnderstandingQuery::Inventory
            | UnderstandingQuery::InventoryPage {
                after: None,
                limit: 32,
            } => {
                entities.extend(live_entities.iter().take(MAX_QUERY_CLAIMS).copied());
                if live_entities.len() > entities.len() {
                    next_cursor = entities.last().map(|entity| entity.id);
                    answer.truncated = true;
                }
                answer.claims.extend(
                    valid_claims
                        .iter()
                        .copied()
                        .filter(|claim| {
                            claim
                                .entity
                                .is_some_and(|id| entities.iter().any(|node| node.id == id))
                        })
                        .take(MAX_QUERY_CLAIMS)
                        .cloned(),
                );
            }
            UnderstandingQuery::InventoryPage { after, limit } => {
                let limit = usize::from(limit.clamp(1, 32));
                let eligible: Vec<_> = live_entities
                    .iter()
                    .filter(|entity| after.is_none_or(|cursor| entity.id > cursor))
                    .take(limit + 1)
                    .copied()
                    .collect();
                let has_more = eligible.len() > limit;
                entities.extend(eligible.into_iter().take(limit));
                if has_more {
                    next_cursor = entities.last().map(|entity| entity.id);
                    answer.truncated = true;
                }
                answer.claims.extend(
                    valid_claims
                        .iter()
                        .copied()
                        .filter(|claim| {
                            claim
                                .entity
                                .is_some_and(|id| entities.iter().any(|entity| entity.id == id))
                        })
                        .take(MAX_QUERY_CLAIMS)
                        .cloned(),
                );
            }
            UnderstandingQuery::ExplainEntity { entity, max_hops } => {
                let mut related = std::collections::BTreeSet::new();
                if live_entity_ids.contains(&entity) {
                    related.insert(entity);
                }
                for _ in 0..max_hops.min(3) {
                    for relation in &live_relations {
                        if related.contains(&relation.from) && related.len() < 128 {
                            related.insert(relation.to);
                        }
                    }
                }
                answer.claims.extend(
                    valid_claims
                        .iter()
                        .copied()
                        .filter(|c| c.entity.is_some_and(|id| related.contains(&id)))
                        .take(MAX_QUERY_CLAIMS)
                        .cloned(),
                );
                entities.extend(
                    live_entities
                        .iter()
                        .filter(|node| related.contains(&node.id))
                        .take(MAX_QUERY_CLAIMS)
                        .copied(),
                );
                relations.extend(
                    live_relations
                        .iter()
                        .filter(|relation| {
                            related.contains(&relation.from) && related.contains(&relation.to)
                        })
                        .take(MAX_QUERY_CLAIMS)
                        .copied()
                        .copied(),
                );
            }
            UnderstandingQuery::ExplainClaim { fact } => {
                answer.claims.extend(
                    valid_claims
                        .iter()
                        .copied()
                        .filter(|c| c.fact == Some(fact))
                        .take(1)
                        .cloned(),
                );
                if answer.claims.is_empty() {
                    answer.missing.push(CoverageGap::SemanticUnknown);
                }
            }
            UnderstandingQuery::ExplainChange {
                from_revision,
                to_revision,
            } => {
                if from_revision >= to_revision {
                    answer.missing.push(CoverageGap::SemanticUnknown);
                } else {
                    changes.extend(
                        self.changes
                            .iter()
                            .filter(|change| {
                                change.revision > from_revision && change.revision <= to_revision
                            })
                            .take(MAX_QUERY_CLAIMS)
                            .cloned(),
                    );
                    if self
                        .changes
                        .first()
                        .is_some_and(|change| change.revision > from_revision.saturating_add(1))
                    {
                        answer.truncated = true;
                        answer.missing.push(CoverageGap::SemanticUnknown);
                    }
                    if changes.is_empty() {
                        answer.missing.push(CoverageGap::SemanticUnknown);
                    }
                }
            }
            UnderstandingQuery::CurrentWorkflow => {
                answer.claims.extend(
                    valid_claims
                        .iter()
                        .copied()
                        .filter(|c| {
                            c.descriptor == Some(DESC_PROCESS_CPU)
                                || c.descriptor == Some(DESC_SESSION)
                        })
                        .take(MAX_QUERY_CLAIMS)
                        .cloned(),
                );
            }
            UnderstandingQuery::Predict { descriptor } => {
                answer.claims.extend(
                    self.forecasts
                        .iter()
                        .filter(|forecast| {
                            forecast.descriptor == descriptor
                                && forecast.status == super::forecast::ForecastStatus::Pending
                        })
                        .filter(|forecast| {
                            !stale && forecast.issued_ns <= now_ns && forecast.expires_ns > now_ns
                        })
                        .filter_map(|forecast| {
                            let value = if forecast.descriptor == DESC_PROCESS_MEMORY {
                                if forecast.source != SourceId(1)
                                    || forecast.unit != Unit::Bytes
                                    || !forecast.estimate.is_finite()
                                    || !(0.0..=(1_u64 << 53) as f64).contains(&forecast.estimate)
                                {
                                    return None;
                                }
                                // Predicted Count is a rounded numerical estimate,
                                // NEVER the original observed Direct Count.
                                FactValue::Count {
                                    value: forecast.estimate.round() as u64,
                                }
                            } else {
                                if !forecast.estimate.is_finite() {
                                    return None;
                                }
                                FactValue::Scalar {
                                    value: forecast.estimate,
                                }
                            };
                            Some(GroundedClaim {
                                fact: None,
                                entity: Some(forecast.entity),
                                descriptor: Some(forecast.descriptor),
                                unit: Some(forecast.unit),
                                knowledge: KnowledgeClass::Predicted,
                                quality: ObservationQuality::Derived,
                                source: Some(forecast.source),
                                source_generation: Some(forecast.source_generation),
                                source_sequence: Some(forecast.issued_sequence),
                                workload_id: Some(forecast.issued_identity.world.workload_id),
                                confidence: None,
                                evidence: forecast.evidence,
                                observed_ns: forecast.issued_ns,
                                expires_host_ns: forecast.expires_ns,
                                value: Some(value),
                            })
                        }),
                );
                if answer.claims.is_empty() {
                    answer.missing.push(CoverageGap::LowPredictiveSupport);
                }
            }
            UnderstandingQuery::Scenario {
                scenario,
                descriptor,
            } => {
                scenario_reply = Some(if stale {
                    ScenarioEstimate::unsupported(scenario, descriptor, ScenarioSupport::Stale)
                } else {
                    self.scenario_priors
                        .iter()
                        .find(|prior| {
                            prior.descriptor == descriptor
                                && prior.scenario == scenario
                                && prior.issued_ns.is_some_and(|issued| issued <= now_ns)
                        })
                        .cloned()
                        .unwrap_or_else(|| {
                            ScenarioEstimate::unsupported(
                                scenario,
                                descriptor,
                                if matches!(
                                    scenario,
                                    UnderstandingScenario::StartCompilation
                                        | UnderstandingScenario::Rest
                                ) {
                                    ScenarioSupport::InsufficientIndependentEpisodes
                                } else {
                                    ScenarioSupport::UnsupportedSensorOrTransition
                                },
                            )
                        })
                });
                if scenario_reply
                    .as_ref()
                    .is_some_and(|estimate| estimate.contextual_estimate.is_none())
                {
                    answer.missing.push(CoverageGap::LowPredictiveSupport);
                }
            }
            UnderstandingQuery::ExplainExpansion { candidate_id } => {
                if !stale {
                    expansion_lineage = self
                        .expansions
                        .iter()
                        .find(|candidate| candidate.id == candidate_id)
                        .map(|candidate| ExpansionLineage {
                            candidate_id,
                            entity: candidate.entity,
                            descriptor: candidate.descriptor,
                            source: candidate.manifest.source,
                            source_generation: candidate.source_generation,
                            observational_generation: candidate.parent_generation,
                            admitted_rsi_generation: candidate.admitted_rsi_generation,
                            stage: candidate.stage,
                            ready_for_authority: candidate.ready_for_authority
                                && exact_ready_witness(candidate),
                            holdout_outcomes: candidate.holdout_outcomes,
                            canary_outcomes: candidate.canary_outcomes,
                            score: self
                                .forecast_scores
                                .iter()
                                .find(|score| {
                                    score.descriptor == candidate.descriptor
                                        && Some(score.entity) == candidate.entity
                                })
                                .copied(),
                            source_status: coverage.get(&candidate.manifest.source).copied(),
                            last_updated_ns: candidate.last_updated_ns,
                            execution_failures: candidate.execution_failures,
                            cost_overrun_streak: candidate.cost_overrun_streak,
                            causal_verified: false,
                        });
                }
                if expansion_lineage.is_none() {
                    answer.missing.push(CoverageGap::SemanticUnknown);
                }
            }
            UnderstandingQuery::ExplainSelf | UnderstandingQuery::KnowledgeGaps => {}
        }
        answer.truncated |= answer.claims.len() > MAX_QUERY_CLAIMS;
        answer.claims.truncate(MAX_QUERY_CLAIMS);
        // A stopped publisher may still hold a historically valid snapshot,
        // but cannot describe its entities, census or own-resource sample as
        // CURRENT. Historical change explanations remain available separately.
        if stale {
            entities.clear();
            relations.clear();
            next_cursor = None;
        }
        let mut self_model = self.self_model;
        if stale {
            self_model.optional_work_allowed = false;
            self_model.cycle_p95_ms = None;
            self_model.own_cycle_us = None;
            self_model.own_cpu_percent = None;
            self_model.own_rss_bytes = None;
        }
        let evolutionary_readiness = self.evolutionary_readiness.at(now_ns, stale, &coverage);
        // A cached self-model's instantaneous cost is not renewed by a
        // query: independent source clocks govern cycle, RSS and CPU values.
        self_model.own_cycle_us = evolutionary_readiness.cost.own_cycle_us;
        self_model.own_rss_bytes = evolutionary_readiness.cost.own_rss_bytes;
        self_model.own_cpu_percent = evolutionary_readiness.cost.own_cpu_percent;
        UnderstandingReply {
            answer,
            self_model,
            coverage,
            source_census,
            service_labels: if stale {
                Vec::new()
            } else {
                self.service_labels
                    .iter()
                    .filter(|service| {
                        service.expires_ns > now_ns
                            && valid_claims.iter().any(|claim| {
                                claim.source == Some(service.source)
                                    && claim.source_generation == Some(service.source_generation)
                                    && claim.entity == Some(service.entity)
                                    && claim.descriptor == Some(DESC_LAUNCHD_RUNNING)
                                    && claim.quality == ObservationQuality::Direct
                            })
                    })
                    .cloned()
                    .collect()
            },
            research_insights: if stale {
                Vec::new()
            } else {
                self.research_insights
                    .iter()
                    .filter(|insight| {
                        insight.expires_ns > now_ns
                            && valid_claims.iter().any(|claim| {
                                claim.source == Some(insight.source)
                                    && claim.source_generation == Some(insight.source_generation)
                                    && claim.fact == Some(insight.source_fact)
                                    && claim.entity == Some(insight.entity)
                            })
                    })
                    .cloned()
                    .collect()
            },
            current_episode: if stale {
                None
            } else {
                self.episodes.last().copied()
            },
            entities,
            next_cursor,
            total_entities: if stale {
                0
            } else {
                live_entities.len().min(u32::MAX as usize) as u32
            },
            changes,
            relations,
            forecasts: self
                .forecasts
                .iter()
                .filter(|forecast| {
                    !stale && forecast.issued_ns <= now_ns && forecast.expires_ns > now_ns
                })
                .cloned()
                .collect(),
            forecast_scores: self.forecast_scores.clone(),
            expansions: if stale {
                Vec::new()
            } else {
                self.expansions
                    .iter()
                    .map(|candidate| {
                        let mut visible = candidate.clone();
                        visible.ready_for_authority &= exact_ready_witness(candidate);
                        visible
                    })
                    .collect()
            },
            investigations: self
                .investigations
                .iter()
                .filter(|report| {
                    !stale
                        || (report.status != super::investigation::InvestigationVerdict::Collecting
                            && !matches!(
                                report.transfer_status,
                                Some(
                                    super::investigation::TransferVerdict::AwaitingNewContext
                                        | super::investigation::TransferVerdict::Collecting
                                )
                            ))
                })
                .cloned()
                .collect(),
            research_portfolio: if stale {
                super::portfolio::ResearchPortfolio::default()
            } else {
                self.research_portfolio.clone()
            },
            evolutionary_readiness,
            technical_task_evidence: if stale {
                super::technical_tasks::TechnicalTaskEvidence::default()
            } else {
                self.technical_task_evidence
            },
            scenario: scenario_reply,
            expansion_lineage,
        }
    }
}

#[derive(Debug, Clone)]
pub struct UnderstandingCycleInput {
    pub identity: UnderstandingIdentity,
    pub now_host_ns: u64,
    pub workload: WorkloadClass,
    pub cycle_p95_ms: Option<f32>,
    pub optional_work_allowed: bool,
}

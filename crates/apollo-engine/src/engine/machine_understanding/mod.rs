//! Bounded, observational model of the machine. This module deliberately has
//! no RootAction, execution, actuator or privilege dependency.
mod declarative;
mod expansion;
mod forecast;
mod investigation;
mod joint_resources;
mod meta_policy;
mod persistence;
mod portfolio;
mod readiness;
mod runtime;
mod sampling;
mod technical_tasks;
mod types;

pub use declarative::{
    ExpansionError, ExpansionManifest, NumericSample, Transform, MAX_INPUTS, MAX_OPERATIONS,
};
pub use expansion::{
    ExpansionPlanner, ExpansionResearchJob, ExpansionWorker, GapDetector, ResearchCompletion,
    ResearchCounters, ResearchSubmit, ResearchTerminal,
};
pub use forecast::{
    ExpansionCandidate, ExpansionKind, ExpansionStage, Forecast, ForecastScore, ForecastStatus,
    ObservationAdmissionProposal,
};
pub use investigation::{
    ExploratoryMethod, InvestigationSummary, InvestigationVerdict, ResearchOutcomeReceipt,
    TransferVerdict, MAX_INVESTIGATION_HISTORY,
};
pub use joint_resources::{
    JointResourceBook, JointResourceCensor, JointResourceEvidence, JointResourcePair,
    JointResourceSampleWindow,
};
pub use meta_policy::{
    evaluate_synthetic_meta_policies, MetaEvaluationError, MetaPolicyComparison, MetaPolicyScore,
    MetaSourceFamily, MetaTaskFixture, MetaTaskPartition, MethodSelectionPolicy,
};
pub use persistence::{MachineUnderstandingCheckpoint, UnderstandingStore};
pub use portfolio::{PortfolioState, ResearchPortfolio};
pub use readiness::{
    EvolutionaryReadiness, LearningBlocker, ObservedResearchCost, ResourceEvidence, ResourceScope,
    ResourceSupport, TaskExecutionEvidenceRequirements, TechnicalLearningHypothesis,
    RESOURCE_SCOPES,
};
pub use runtime::{MachineUnderstandingRuntime, ProducerPermit};
pub use sampling::{
    BoundedProcessSampler, ProcessSamplingScope, ProcessSamplingStats, PROCESS_ANCHOR_WINDOW,
};
pub use technical_tasks::{
    TechnicalTaskCohort, TechnicalTaskEvidence, TechnicalTaskTerminal, TechnicalTaskTerminalKind,
    MAX_TECHNICAL_TERMINALS,
};
pub use types::{
    process_instance_id, process_instance_id_precise, ChangeKind, ChangeSummary, CoverageGap,
    DescriptorId, EntityId, EntityKind, ExpansionLineage, FactDescriptor, FactId, FactValue,
    IngestDisposition, KnowledgeClass, MachineFact, MachineUnderstandingHealth,
    MachineUnderstandingSnapshot, ObservationQuality, ProjectionCell, RelationKind,
    ResearchInsight, ScenarioEstimate, ScenarioSupport, SourceCensus, SourceId, SourceStatus,
    UnderstandingAnswer, UnderstandingCycleInput, UnderstandingIdentity, UnderstandingOrigin,
    UnderstandingProjection, UnderstandingQuery, UnderstandingReply, UnderstandingScenario, Unit,
    ValueKind, WorkloadClass, DESC_APOLLO_CYCLE, DESC_APOLLO_CYCLE_ELAPSED, DESC_CAPABILITY,
    DESC_CONSOLE_SESSION, DESC_DISPLAY_ATTACHED, DESC_DISPLAY_COUNT, DESC_HOST_CPU_BUSY,
    DESC_LAUNCHD_RUNNING, DESC_NETWORK_BYTES_PER_SEC, DESC_PARENT, DESC_PRESSURE, DESC_PROCESS_CPU,
    DESC_PROCESS_MEMORY, DESC_SESSION, MAX_INGEST_BATCH,
};

use std::sync::{Arc, OnceLock, RwLock};

fn published_slot() -> &'static RwLock<Option<Arc<MachineUnderstandingSnapshot>>> {
    static PUBLISHED: OnceLock<RwLock<Option<Arc<MachineUnderstandingSnapshot>>>> = OnceLock::new();
    PUBLISHED.get_or_init(|| RwLock::new(None))
}

/// One immutable view from the owner's daemon loop, read by socket requests.
pub fn publish_view(snapshot: Arc<MachineUnderstandingSnapshot>) {
    if let Ok(mut slot) = published_slot().try_write() {
        *slot = Some(snapshot);
    }
}

pub fn query_published(query: UnderstandingQuery) -> Option<UnderstandingReply> {
    let now_ns = crate::engine::daemon_helpers::shared_host_monotonic_ns()?;
    published_slot()
        .read()
        .ok()?
        .as_ref()
        .map(|snapshot| snapshot.answer_at(query, now_ns))
}

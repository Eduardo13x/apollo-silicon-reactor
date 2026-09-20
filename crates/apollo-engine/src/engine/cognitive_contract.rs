//! Typed contracts between cognitive teachers, the unified model and action
//! delivery. These types carry identity and provenance so a late producer
//! cannot become an approved decision merely by constructing a `RootAction`.

use crate::engine::action_accumulator::{ActionPhase, EmitContext};
use crate::engine::audit_types::DecisionReason;
use crate::engine::rsi::GenerationId;
use crate::engine::telemetry_medallion::{ActuatorObjective, EvidenceTier};
use crate::engine::types::RootAction;
use crate::engine::world_state::WorldIdentity;
use serde::{Deserialize, Serialize};

pub const MAX_SUPPORT_ORIGINS: usize = 32;
pub const MAX_COORDINATED_STEPS: usize = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CognitiveIdentity {
    pub world: WorldIdentity,
    pub generation: GenerationId,
}

impl CognitiveIdentity {
    pub fn try_new(world: WorldIdentity, generation: GenerationId) -> Result<Self, &'static str> {
        if world.daemon_epoch == 0 || world.revision == 0 || world.capability_revision == 0 {
            return Err("world identity is incomplete");
        }
        Ok(Self { world, generation })
    }

    pub fn is_current_for(self, current: Self) -> bool {
        self.generation == current.generation && self.world.accepts_result_for(current.world)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ExpertId {
    Native,
    WorldModel,
    Jepa,
    Nars,
    Markov,
    Mpc,
    Causal,
    Survival,
    Companion,
    LearnedPolicy,
    DeterministicOracle,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SignalFamily {
    Representation,
    Dynamics,
    Temporal,
    Belief,
    Causal,
    Value,
    Planning,
    Survival,
    Memory,
    Scheduling,
    Network,
    Energy,
    Interaction,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NominationSource {
    NativeTargeting,
    LearnedPolicy,
    Markov,
    WorldModel,
    Jepa,
    Nars,
    Mpc,
    Causal,
    Survival,
    Companion,
    Reflex,
    SysctlGovernor,
    IoGovernor,
    NetworkGovernor,
    EnergyGovernor,
    LegacyAdapter,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct EvidenceOrigin {
    pub episode: u64,
    pub signal_family: SignalFamily,
    pub producer: ExpertId,
    pub correlation_group: u64,
}

impl EvidenceOrigin {
    pub fn try_new(
        episode: u64,
        signal_family: SignalFamily,
        producer: ExpertId,
        correlation_group: u64,
    ) -> Result<Self, &'static str> {
        if episode == 0 {
            return Err("episode must be nonzero");
        }
        if correlation_group == 0 {
            return Err("correlation group must be nonzero");
        }
        Ok(Self {
            episode,
            signal_family,
            producer,
            correlation_group,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BoundedProbability(f32);

impl BoundedProbability {
    pub fn try_new(value: f32) -> Result<Self, &'static str> {
        if !value.is_finite() {
            return Err("probability must be finite");
        }
        if !(0.0..=1.0).contains(&value) {
            return Err("probability must be in unit interval");
        }
        Ok(Self(value))
    }

    pub const fn get(self) -> f32 {
        self.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundedSupportSet {
    origins: Vec<EvidenceOrigin>,
}

impl Default for BoundedSupportSet {
    fn default() -> Self {
        Self::new()
    }
}

impl BoundedSupportSet {
    pub fn new() -> Self {
        Self {
            origins: Vec::with_capacity(MAX_SUPPORT_ORIGINS),
        }
    }

    /// A correlation group is a single piece of evidence even if several
    /// specialists derived a signal from it.
    pub fn insert(&mut self, origin: EvidenceOrigin) -> bool {
        if self.origins.len() >= MAX_SUPPORT_ORIGINS
            || self
                .origins
                .iter()
                .any(|existing| existing.correlation_group == origin.correlation_group)
        {
            return false;
        }
        self.origins.push(origin);
        true
    }

    pub fn len(&self) -> usize {
        self.origins.len()
    }

    pub fn is_empty(&self) -> bool {
        self.origins.is_empty()
    }

    pub fn origins(&self) -> &[EvidenceOrigin] {
        &self.origins
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CognitiveProcessTarget {
    pub pid: u32,
    pub name: String,
    pub start_sec: u64,
    pub start_usec: u64,
}

impl CognitiveProcessTarget {
    pub fn try_new(
        pid: u32,
        name: String,
        start_sec: u64,
        start_usec: u64,
    ) -> Result<Self, &'static str> {
        if pid == 0 {
            return Err("process target pid must be nonzero");
        }
        if name.is_empty() {
            return Err("process target name must be nonempty");
        }
        Ok(Self {
            pid,
            name,
            start_sec,
            start_usec,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IntentRationale {
    pub reason: String,
    pub decision_reason: DecisionReason,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessIntent {
    pub target: CognitiveProcessTarget,
    pub rationale: IntentRationale,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThrottleIntent {
    pub process: ProcessIntent,
    pub aggressive: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadQosIntent {
    pub process: ProcessIntent,
    pub thread_index: u32,
    pub tier: String,
    pub affinity_tag: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KernelTuningIntent {
    pub key: String,
    pub value: String,
    pub rationale: IntentRationale,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryPolicyIntent {
    pub target: Option<CognitiveProcessTarget>,
    pub priority: i32,
    pub rationale: IntentRationale,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpotlightIntent {
    pub enabled: bool,
    pub rationale: IntentRationale,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuarantineIntent {
    pub daemon: String,
    pub active: bool,
    pub rationale: IntentRationale,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrewarmIntent {
    pub application_class: String,
    pub target: Option<CognitiveProcessTarget>,
    pub ttl_cycles: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum IoPolicyKind {
    ReleaseRestriction,
    Background,
    Interactive,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IoPolicyIntent {
    pub target: CognitiveProcessTarget,
    pub policy: IoPolicyKind,
    pub ttl_cycles: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum NetworkPolicyKind {
    ProtectRealtime,
    BackgroundTransfer,
    RestoreDefault,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkPolicyIntent {
    pub policy: NetworkPolicyKind,
    pub ttl_cycles: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum EnergyPolicyKind {
    FavorResponsiveness,
    FavorEfficiency,
    RestoreDefault,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnergyPolicyIntent {
    pub policy: EnergyPolicyKind,
    pub ttl_cycles: u16,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoordinatedIntent {
    pub steps: Vec<CoordinatedStep>,
}

impl CoordinatedIntent {
    pub fn try_new(steps: Vec<CoordinatedStep>) -> Result<Self, &'static str> {
        if steps.is_empty() {
            return Err("coordinated intent requires a step");
        }
        if steps.len() > MAX_COORDINATED_STEPS {
            return Err("coordinated intent exceeds step limit");
        }
        Ok(Self { steps })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CoordinatedStep {
    Prewarm(PrewarmIntent),
    ProcessBoost(ProcessIntent),
    ThreadQos(ThreadQosIntent),
    IoPolicy(IoPolicyIntent),
    NetworkPolicy(NetworkPolicyIntent),
    EnergyPolicy(EnergyPolicyIntent),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum UnifiedIntent {
    ProcessBoost(ProcessIntent),
    ProcessThrottle(ThrottleIntent),
    ProcessFreeze(ProcessIntent),
    ProcessUnfreeze(ProcessIntent),
    ThreadQos(ThreadQosIntent),
    KernelTuning(KernelTuningIntent),
    MemoryPolicy(MemoryPolicyIntent),
    Spotlight(SpotlightIntent),
    Quarantine(QuarantineIntent),
    Prewarm(PrewarmIntent),
    IoPolicy(IoPolicyIntent),
    NetworkPolicy(NetworkPolicyIntent),
    EnergyPolicy(EnergyPolicyIntent),
    Coordinated(CoordinatedIntent),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IntentSemanticKey {
    Process {
        kind: &'static str,
        target: CognitiveProcessTarget,
        rationale: IntentRationale,
        aggressive: Option<bool>,
        thread_index: Option<u32>,
        tier: Option<String>,
        affinity_tag: Option<Option<u32>>,
    },
    Kernel {
        key: String,
        value: String,
        rationale: IntentRationale,
    },
    Memory {
        target: Option<CognitiveProcessTarget>,
        priority: i32,
        rationale: IntentRationale,
    },
    Spotlight {
        enabled: bool,
        rationale: IntentRationale,
    },
    Quarantine {
        daemon: String,
        active: bool,
        rationale: IntentRationale,
    },
    Prewarm {
        application_class: String,
        target: Option<CognitiveProcessTarget>,
        ttl_cycles: u16,
    },
    Io {
        target: CognitiveProcessTarget,
        policy: IoPolicyKind,
        ttl_cycles: u16,
    },
    Network {
        policy: NetworkPolicyKind,
        ttl_cycles: u16,
    },
    Energy {
        policy: EnergyPolicyKind,
        ttl_cycles: u16,
    },
    Coordinated(Vec<IntentSemanticKey>),
}

impl UnifiedIntent {
    pub fn from_root_action(action: &RootAction) -> Result<Self, &'static str> {
        let rationale = |reason: &str, decision_reason: &DecisionReason| IntentRationale {
            reason: reason.to_string(),
            decision_reason: decision_reason.clone(),
        };
        let process = |pid: u32,
                       name: &str,
                       start_sec: u64,
                       start_usec: u64,
                       reason: &str,
                       decision_reason: &DecisionReason| {
            CognitiveProcessTarget::try_new(pid, name.to_string(), start_sec, start_usec).map(
                |target| ProcessIntent {
                    target,
                    rationale: rationale(reason, decision_reason),
                },
            )
        };

        match action {
            RootAction::BoostProcess {
                pid,
                name,
                reason,
                decision_reason,
                start_sec,
                start_usec,
            } => process(*pid, name, *start_sec, *start_usec, reason, decision_reason)
                .map(Self::ProcessBoost),
            RootAction::ThrottleProcess {
                pid,
                name,
                aggressive,
                reason,
                decision_reason,
                start_sec,
                start_usec,
            } => process(*pid, name, *start_sec, *start_usec, reason, decision_reason).map(
                |process| {
                    Self::ProcessThrottle(ThrottleIntent {
                        process,
                        aggressive: *aggressive,
                    })
                },
            ),
            RootAction::FreezeProcess {
                pid,
                name,
                reason,
                decision_reason,
                start_sec,
                start_usec,
            } => process(*pid, name, *start_sec, *start_usec, reason, decision_reason)
                .map(Self::ProcessFreeze),
            RootAction::UnfreezeProcess {
                pid,
                name,
                reason,
                decision_reason,
                start_sec,
                start_usec,
            } => process(*pid, name, *start_sec, *start_usec, reason, decision_reason)
                .map(Self::ProcessUnfreeze),
            RootAction::SetThreadQoS {
                pid,
                name,
                thread_index,
                tier,
                affinity_tag,
                reason,
                decision_reason,
                start_sec,
                start_usec,
            } => process(*pid, name, *start_sec, *start_usec, reason, decision_reason).map(
                |process| {
                    Self::ThreadQos(ThreadQosIntent {
                        process,
                        thread_index: *thread_index,
                        tier: tier.clone(),
                        affinity_tag: *affinity_tag,
                    })
                },
            ),
            RootAction::SetSysctl(action) => Ok(Self::KernelTuning(KernelTuningIntent {
                key: action.key().to_string(),
                value: action.value().to_string(),
                rationale: rationale(action.reason(), action.decision_reason()),
            })),
            RootAction::SetMemorystatus {
                pid,
                priority,
                reason,
                decision_reason,
                start_sec,
                start_usec,
            } => Ok(Self::MemoryPolicy(MemoryPolicyIntent {
                target: if *pid == 0 {
                    None
                } else {
                    Some(CognitiveProcessTarget {
                        pid: *pid,
                        name: String::new(),
                        start_sec: *start_sec,
                        start_usec: *start_usec,
                    })
                },
                priority: *priority,
                rationale: rationale(reason, decision_reason),
            })),
            RootAction::ToggleSpotlight {
                enabled,
                reason,
                decision_reason,
            } => Ok(Self::Spotlight(SpotlightIntent {
                enabled: *enabled,
                rationale: rationale(reason, decision_reason),
            })),
            RootAction::QuarantineDaemon {
                daemon,
                active,
                reason,
                decision_reason,
            } => Ok(Self::Quarantine(QuarantineIntent {
                daemon: daemon.clone(),
                active: *active,
                rationale: rationale(reason, decision_reason),
            })),
        }
    }

    pub fn semantic_key(&self) -> IntentSemanticKey {
        match self {
            Self::ProcessBoost(process) => process_key("boost", process, None, None, None, None),
            Self::ProcessThrottle(throttle) => process_key(
                "throttle",
                &throttle.process,
                Some(throttle.aggressive),
                None,
                None,
                None,
            ),
            Self::ProcessFreeze(process) => process_key("freeze", process, None, None, None, None),
            Self::ProcessUnfreeze(process) => {
                process_key("unfreeze", process, None, None, None, None)
            }
            Self::ThreadQos(qos) => process_key(
                "thread-qos",
                &qos.process,
                None,
                Some(qos.thread_index),
                Some(qos.tier.clone()),
                Some(qos.affinity_tag),
            ),
            Self::KernelTuning(kernel) => IntentSemanticKey::Kernel {
                key: kernel.key.clone(),
                value: kernel.value.clone(),
                rationale: kernel.rationale.clone(),
            },
            Self::MemoryPolicy(memory) => IntentSemanticKey::Memory {
                target: memory.target.clone(),
                priority: memory.priority,
                rationale: memory.rationale.clone(),
            },
            Self::Spotlight(spotlight) => IntentSemanticKey::Spotlight {
                enabled: spotlight.enabled,
                rationale: spotlight.rationale.clone(),
            },
            Self::Quarantine(quarantine) => IntentSemanticKey::Quarantine {
                daemon: quarantine.daemon.clone(),
                active: quarantine.active,
                rationale: quarantine.rationale.clone(),
            },
            Self::Prewarm(prewarm) => IntentSemanticKey::Prewarm {
                application_class: prewarm.application_class.clone(),
                target: prewarm.target.clone(),
                ttl_cycles: prewarm.ttl_cycles,
            },
            Self::IoPolicy(io) => IntentSemanticKey::Io {
                target: io.target.clone(),
                policy: io.policy,
                ttl_cycles: io.ttl_cycles,
            },
            Self::NetworkPolicy(network) => IntentSemanticKey::Network {
                policy: network.policy,
                ttl_cycles: network.ttl_cycles,
            },
            Self::EnergyPolicy(energy) => IntentSemanticKey::Energy {
                policy: energy.policy,
                ttl_cycles: energy.ttl_cycles,
            },
            Self::Coordinated(coordinated) => IntentSemanticKey::Coordinated(
                coordinated
                    .steps
                    .iter()
                    .map(CoordinatedStep::semantic_key)
                    .collect(),
            ),
        }
    }
}

fn process_key(
    kind: &'static str,
    process: &ProcessIntent,
    aggressive: Option<bool>,
    thread_index: Option<u32>,
    tier: Option<String>,
    affinity_tag: Option<Option<u32>>,
) -> IntentSemanticKey {
    IntentSemanticKey::Process {
        kind,
        target: process.target.clone(),
        rationale: process.rationale.clone(),
        aggressive,
        thread_index,
        tier,
        affinity_tag,
    }
}

impl CoordinatedStep {
    fn semantic_key(&self) -> IntentSemanticKey {
        match self {
            Self::Prewarm(intent) => UnifiedIntent::Prewarm(intent.clone()).semantic_key(),
            Self::ProcessBoost(intent) => {
                UnifiedIntent::ProcessBoost(intent.clone()).semantic_key()
            }
            Self::ThreadQos(intent) => UnifiedIntent::ThreadQos(intent.clone()).semantic_key(),
            Self::IoPolicy(intent) => UnifiedIntent::IoPolicy(intent.clone()).semantic_key(),
            Self::NetworkPolicy(intent) => {
                UnifiedIntent::NetworkPolicy(intent.clone()).semantic_key()
            }
            Self::EnergyPolicy(intent) => {
                UnifiedIntent::EnergyPolicy(intent.clone()).semantic_key()
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutcomeDirection {
    Improve,
    Preserve,
    Recover,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExpectedOutcome {
    pub objective: ActuatorObjective,
    pub direction: OutcomeDirection,
    pub horizon_cycles: u16,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ActionNomination {
    pub identity: CognitiveIdentity,
    pub source: NominationSource,
    pub origin: EvidenceOrigin,
    pub intent: UnifiedIntent,
    pub expected: ExpectedOutcome,
    pub uncertainty: BoundedProbability,
    pub tier: EvidenceTier,
}

impl ActionNomination {
    #[allow(clippy::too_many_arguments)]
    pub fn try_new(
        identity: CognitiveIdentity,
        source: NominationSource,
        origin: EvidenceOrigin,
        intent: UnifiedIntent,
        expected: ExpectedOutcome,
        uncertainty: BoundedProbability,
        tier: EvidenceTier,
    ) -> Result<Self, &'static str> {
        if expected.horizon_cycles == 0 {
            return Err("expected outcome horizon must be nonzero");
        }
        Ok(Self {
            identity,
            source,
            origin,
            intent,
            expected,
            uncertainty,
            tier,
        })
    }
}

#[derive(Debug, Clone)]
pub enum AccumulatedAction {
    Adaptive(ActionNomination),
    Mechanical {
        action: RootAction,
        context: EmitContext,
    },
}

#[derive(Debug, Clone, Default)]
pub struct ActionBatch {
    pub entries: Vec<AccumulatedAction>,
}

/// The only terminal form accepted by the Unified planner while legacy
/// producers are being migrated. Adaptive `RootAction`s become attributable
/// nominations; rollback and restore actions remain mechanical.
#[derive(Debug, Clone, Default)]
pub struct PlanningInputs {
    pub nominations: Vec<ActionNomination>,
    pub mechanical: Vec<(RootAction, EmitContext)>,
}

impl ActionBatch {
    pub fn adaptive(&self) -> impl Iterator<Item = &ActionNomination> {
        self.entries.iter().filter_map(|entry| match entry {
            AccumulatedAction::Adaptive(nomination) => Some(nomination),
            AccumulatedAction::Mechanical { .. } => None,
        })
    }

    pub fn mechanical(&self) -> impl Iterator<Item = (&RootAction, EmitContext)> {
        self.entries.iter().filter_map(|entry| match entry {
            AccumulatedAction::Adaptive(_) => None,
            AccumulatedAction::Mechanical { action, context } => Some((action, *context)),
        })
    }

    pub fn into_planning_inputs(self, identity: CognitiveIdentity, episode: u64) -> PlanningInputs {
        let mut output = PlanningInputs::default();
        for entry in self.entries {
            match entry {
                AccumulatedAction::Adaptive(nomination) => output.nominations.push(nomination),
                AccumulatedAction::Mechanical { action, context } => {
                    if let Some(nomination) =
                        legacy_adaptive_nomination(&action, context, identity, episode)
                    {
                        output.nominations.push(nomination);
                    } else {
                        output.mechanical.push((action, context));
                    }
                }
            }
        }
        output
    }
}

fn legacy_adaptive_nomination(
    action: &RootAction,
    context: EmitContext,
    identity: CognitiveIdentity,
    episode: u64,
) -> Option<ActionNomination> {
    if episode == 0
        || !matches!(
            action,
            RootAction::BoostProcess { .. }
                | RootAction::ThrottleProcess { .. }
                | RootAction::FreezeProcess { .. }
                | RootAction::SetThreadQoS { .. }
        )
    {
        return None;
    }
    let (objective, direction) = match action {
        RootAction::BoostProcess { .. } | RootAction::SetThreadQoS { .. } => {
            (ActuatorObjective::Responsiveness, OutcomeDirection::Improve)
        }
        RootAction::ThrottleProcess { .. } => {
            (ActuatorObjective::PressureRelief, OutcomeDirection::Improve)
        }
        RootAction::FreezeProcess { .. } => {
            (ActuatorObjective::Recovery, OutcomeDirection::Recover)
        }
        _ => return None,
    };
    let intent = UnifiedIntent::from_root_action(action).ok()?;
    ActionNomination::try_new(
        identity,
        source_from_context(context.phase),
        EvidenceOrigin::try_new(episode, SignalFamily::Planning, ExpertId::Native, episode).ok()?,
        intent,
        ExpectedOutcome {
            objective,
            direction,
            horizon_cycles: 2,
        },
        BoundedProbability::try_new(0.3).ok()?,
        EvidenceTier::Bronze,
    )
    .ok()
}

fn source_from_context(phase: ActionPhase) -> NominationSource {
    match phase {
        ActionPhase::Decide => NominationSource::NativeTargeting,
        ActionPhase::LearnedPolicy => NominationSource::LearnedPolicy,
        ActionPhase::ClusterActions => NominationSource::Companion,
        ActionPhase::AgentActions | ActionPhase::Reactor => NominationSource::Reflex,
        ActionPhase::Survival => NominationSource::Survival,
        ActionPhase::SysctlGovernor => NominationSource::SysctlGovernor,
        ActionPhase::PagingHints => NominationSource::IoGovernor,
        ActionPhase::NetworkOptimizer => NominationSource::NetworkGovernor,
        ActionPhase::SkillTick
        | ActionPhase::Heuristic
        | ActionPhase::StaleApps
        | ActionPhase::FreezeExecutor
        | ActionPhase::DispatchTick
        | ActionPhase::Other => NominationSource::LegacyAdapter,
    }
}

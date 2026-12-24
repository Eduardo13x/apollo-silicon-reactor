//! Typed contracts between cognitive teachers, the unified model and action
//! delivery. These types carry identity and provenance so a late producer
//! cannot become an approved decision merely by constructing a `RootAction`.

use crate::engine::action_accumulator::{ActionPhase, EmitContext, MAX_ADAPTIVE_ENTRIES_PER_CYCLE};
use crate::engine::audit_types::DecisionReason;
use crate::engine::rsi::GenerationId;
use crate::engine::telemetry_medallion::{ActuatorObjective, EvidenceTier};
use crate::engine::types::RootAction;
use crate::engine::world_state::WorldIdentity;
use std::fmt;

use serde::de::{Error as DeError, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};

pub const MAX_SUPPORT_ORIGINS: usize = 32;
pub const MAX_COORDINATED_STEPS: usize = 4;
const COGNITIVE_PROBABILITY_SCALE: f32 = 10_000.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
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

    pub fn materialization_preconditions_match(self, current: Self) -> bool {
        self.world.kill_switch == current.world.kill_switch
            && self.world.sleeping == current.world.sleeping
            && self.world.thermal_revision == current.world.thermal_revision
    }
}

/// Unique identity of a nomination within one accepted cognitive world.
/// `sequence` is assigned by the bounded planner in input order and is never
/// reused across different world revisions or generations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ProposalId {
    pub identity: CognitiveIdentity,
    pub sequence: u32,
}

impl ProposalId {
    pub const fn new(identity: CognitiveIdentity, sequence: u32) -> Self {
        Self { identity, sequence }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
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

impl Serialize for BoundedProbability {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_f32(self.0)
    }
}
impl<'de> Deserialize<'de> for BoundedProbability {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = f32::deserialize(deserializer)?;
        Self::try_new(value).map_err(D::Error::custom)
    }
}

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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoundedSupportSet {
    #[serde(deserialize_with = "deserialize_support_origins")]
    origins: Vec<EvidenceOrigin>,
}

fn deserialize_support_origins<'de, D>(deserializer: D) -> Result<Vec<EvidenceOrigin>, D::Error>
where
    D: Deserializer<'de>,
{
    struct SupportOriginsVisitor;

    impl<'de> Visitor<'de> for SupportOriginsVisitor {
        type Value = Vec<EvidenceOrigin>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(formatter, "at most {MAX_SUPPORT_ORIGINS} support origins")
        }

        fn visit_seq<A>(self, mut sequence: A) -> Result<Self::Value, A::Error>
        where
            A: SeqAccess<'de>,
        {
            let mut origins =
                Vec::with_capacity(MAX_SUPPORT_ORIGINS.min(sequence.size_hint().unwrap_or(0)));
            while let Some(origin) = sequence.next_element()? {
                if origins.len() == MAX_SUPPORT_ORIGINS {
                    return Err(A::Error::invalid_length(MAX_SUPPORT_ORIGINS + 1, &self));
                }
                origins.push(origin);
            }
            Ok(origins)
        }
    }

    deserializer.deserialize_seq(SupportOriginsVisitor)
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

    pub fn sanitized(&self) -> Option<Self> {
        if self.origins.len() > MAX_SUPPORT_ORIGINS {
            return None;
        }
        let mut bounded = Self::new();
        for origin in &self.origins {
            if origin.episode == 0 || origin.correlation_group == 0 || !bounded.insert(*origin) {
                return None;
            }
        }
        Some(bounded)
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
    #[serde(default)]
    pub thread_id: u64,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProcessSemanticKind {
    Boost,
    Throttle,
    Freeze,
    Unfreeze,
    ThreadQos,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum IntentSemanticKey {
    Process {
        kind: ProcessSemanticKind,
        target: CognitiveProcessTarget,
        rationale: IntentRationale,
        aggressive: Option<bool>,
        thread_id: Option<u64>,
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
    pub fn validate(&self) -> Result<(), &'static str> {
        let process = |target: &CognitiveProcessTarget| {
            if target.pid == 0 {
                return Err("process target pid must be nonzero");
            }
            if target.name.is_empty() {
                return Err("process target name must be nonempty");
            }
            Ok(())
        };
        let prewarm = |intent: &PrewarmIntent| {
            if intent.application_class.is_empty() || intent.ttl_cycles == 0 {
                return Err("invalid prewarm intent");
            }
            if let Some(target) = intent.target.as_ref() {
                process(target)?;
            }
            Ok(())
        };
        let io = |intent: &IoPolicyIntent| {
            process(&intent.target)?;
            if intent.ttl_cycles == 0 {
                return Err("invalid io policy intent");
            }
            Ok(())
        };
        let network = |intent: &NetworkPolicyIntent| {
            (intent.ttl_cycles > 0)
                .then_some(())
                .ok_or("invalid network policy intent")
        };
        let energy = |intent: &EnergyPolicyIntent| {
            (intent.ttl_cycles > 0)
                .then_some(())
                .ok_or("invalid energy policy intent")
        };

        match self {
            Self::ProcessBoost(intent)
            | Self::ProcessFreeze(intent)
            | Self::ProcessUnfreeze(intent) => process(&intent.target),
            Self::ProcessThrottle(intent) => process(&intent.process.target),
            Self::ThreadQos(intent) => {
                process(&intent.process.target)?;
                (!intent.tier.is_empty())
                    .then_some(())
                    .ok_or("thread qos tier must be nonempty")
            }
            Self::KernelTuning(intent) => (!intent.key.is_empty() && !intent.value.is_empty())
                .then_some(())
                .ok_or("kernel tuning intent is incomplete"),
            Self::MemoryPolicy(intent) => {
                if let Some(target) = intent.target.as_ref() {
                    if target.pid == 0 {
                        return Err("memory target pid must be nonzero");
                    }
                }
                Ok(())
            }
            Self::Spotlight(_) => Ok(()),
            Self::Quarantine(intent) => (!intent.daemon.is_empty())
                .then_some(())
                .ok_or("quarantine daemon must be nonempty"),
            Self::Prewarm(intent) => prewarm(intent),
            Self::IoPolicy(intent) => io(intent),
            Self::NetworkPolicy(intent) => network(intent),
            Self::EnergyPolicy(intent) => energy(intent),
            Self::Coordinated(intent) => {
                if intent.steps.is_empty() || intent.steps.len() > MAX_COORDINATED_STEPS {
                    return Err("invalid coordinated intent");
                }
                for step in &intent.steps {
                    match step {
                        CoordinatedStep::Prewarm(intent) => prewarm(intent)?,
                        CoordinatedStep::ProcessBoost(intent) => process(&intent.target)?,
                        CoordinatedStep::ThreadQos(intent) => {
                            process(&intent.process.target)?;
                            if intent.tier.is_empty() {
                                return Err("thread qos tier must be nonempty");
                            }
                        }
                        CoordinatedStep::IoPolicy(intent) => io(intent)?,
                        CoordinatedStep::NetworkPolicy(intent) => network(intent)?,
                        CoordinatedStep::EnergyPolicy(intent) => energy(intent)?,
                    }
                }
                Ok(())
            }
        }
    }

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
                thread_id,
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
                        thread_id: *thread_id,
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

    /// Independently reconstruct the actual actuator payload and compare it
    /// with the authorized intent. Never call the forward projector here.
    /// A clamped or otherwise rewritten value requires a new authorization.
    pub fn verifies_root_projection(&self, action: &RootAction) -> bool {
        self.validate().is_ok()
            && Self::from_root_action(action)
                .is_ok_and(|actual| self.same_materialized_actuator(&actual))
    }

    /// Whether two intents are the same host actuation.
    ///
    /// `SetMemorystatus` has no process name, so reconstructing it produces an
    /// empty name. That reconstruction is still the decision that named the
    /// process, provided pid, start time, priority, and rationale match. Two
    /// nonempty names that differ stay distinct.
    pub fn same_materialized_actuator(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::MemoryPolicy(left), Self::MemoryPolicy(right)) => {
                left.priority == right.priority
                    && left.rationale == right.rationale
                    && memory_targets_same_actuation(&left.target, &right.target)
            }
            _ => self == other,
        }
    }

    pub fn semantic_key(&self) -> IntentSemanticKey {
        match self {
            Self::ProcessBoost(process) => {
                process_key(ProcessSemanticKind::Boost, process, None, None, None, None)
            }
            Self::ProcessThrottle(throttle) => process_key(
                ProcessSemanticKind::Throttle,
                &throttle.process,
                Some(throttle.aggressive),
                None,
                None,
                None,
            ),
            Self::ProcessFreeze(process) => {
                process_key(ProcessSemanticKind::Freeze, process, None, None, None, None)
            }
            Self::ProcessUnfreeze(process) => process_key(
                ProcessSemanticKind::Unfreeze,
                process,
                None,
                None,
                None,
                None,
            ),
            Self::ThreadQos(qos) => process_key(
                ProcessSemanticKind::ThreadQos,
                &qos.process,
                None,
                Some(qos.thread_id),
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

#[cfg(test)]
mod independent_root_projection_tests {
    use super::*;

    #[test]
    fn rejects_identity_affinity_and_rationale_substitution() {
        let make = |start_usec, affinity_tag, reason: &str| RootAction::SetThreadQoS {
            pid: 42,
            name: "worker".into(),
            thread_id: 7,
            tier: "utility".into(),
            reason: reason.into(),
            decision_reason: DecisionReason::PressureContext,
            affinity_tag,
            start_sec: 100,
            start_usec,
        };
        let action = make(1, None, "authorized");
        let intent = UnifiedIntent::from_root_action(&action).unwrap();
        assert!(intent.verifies_root_projection(&action));
        assert!(!intent.verifies_root_projection(&make(2, None, "authorized")));
        assert!(!intent.verifies_root_projection(&make(1, Some(0), "authorized")));
        assert!(!intent.verifies_root_projection(&make(1, None, "forged")));
    }
}

fn memory_targets_same_actuation(
    left: &Option<CognitiveProcessTarget>,
    right: &Option<CognitiveProcessTarget>,
) -> bool {
    match (left, right) {
        (None, None) => true,
        (Some(left), Some(right)) => {
            left.pid == right.pid
                && left.start_sec == right.start_sec
                && left.start_usec == right.start_usec
                && (left.name == right.name || left.name.is_empty() || right.name.is_empty())
        }
        _ => false,
    }
}

fn process_key(
    kind: ProcessSemanticKind,
    process: &ProcessIntent,
    aggressive: Option<bool>,
    thread_id: Option<u64>,
    tier: Option<String>,
    affinity_tag: Option<Option<u32>>,
) -> IntentSemanticKey {
    IntentSemanticKey::Process {
        kind,
        target: process.target.clone(),
        rationale: process.rationale.clone(),
        aggressive,
        thread_id,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum OutcomeDirection {
    Improve,
    Preserve,
    Recover,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExpectedOutcome {
    pub objective: ActuatorObjective,
    pub direction: OutcomeDirection,
    pub horizon_cycles: u16,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CognitiveDecisionContext {
    pub identity: CognitiveIdentity,
    pub intent: UnifiedIntent,
    pub support: BoundedSupportSet,
    pub expected: ExpectedOutcome,
    /// Per-cycle proposal identity joined to this durable decision when an
    /// Apply is materialized. Legacy ledger entries omit it.
    #[serde(default)]
    proposal_id: Option<ProposalId>,
    /// Proposal-time score emitted by the Unified Core. Quantized so the
    /// persisted ledger context remains Eq/serde friendly without teaching a
    /// later stage to reconstruct probability from outcome-time state.
    #[serde(default)]
    proposal_probability_q: Option<u16>,
    #[serde(default)]
    proposal_confidence_q: Option<u16>,
    /// Projection id for this Apply. Absent until materialization stamps it.
    /// Zero is not a valid id. Old ledgers omit the field and stay unstamped.
    #[serde(default)]
    materialization_id: Option<u64>,
    /// Terminal projection reason. Empty until materialization stamps it.
    #[serde(default)]
    materialization_reason: String,
    #[serde(default)]
    materialized_action_digest: Option<[u8; 32]>,
    /// Admission id derived from the materialization id and the terminal reason.
    /// Absent until admission stamps it. Zero is not a valid id.
    #[serde(default)]
    admission_id: Option<u64>,
    /// Admission terminal. `admitted` or the block reason. Empty until stamped.
    #[serde(default)]
    admission_reason: String,
    /// Execution id derived from the admission id and the actuator result.
    /// Absent until an execution terminal is observed. Zero is not a valid id.
    #[serde(default)]
    execution_id: Option<u64>,
    /// Actuator result: applied, failed, no-op, or reverted. Not an effect.
    #[serde(default)]
    execution_result: String,
}

impl CognitiveDecisionContext {
    pub fn try_new(
        identity: CognitiveIdentity,
        intent: UnifiedIntent,
        support: BoundedSupportSet,
        expected: ExpectedOutcome,
    ) -> Result<Self, &'static str> {
        CognitiveIdentity::try_new(identity.world, identity.generation)?;
        if expected.horizon_cycles == 0 {
            return Err("expected outcome horizon must be nonzero");
        }
        intent.validate()?;
        let support = support.sanitized().ok_or("invalid bounded support")?;
        Ok(Self {
            identity,
            intent,
            support,
            expected,
            proposal_id: None,
            proposal_probability_q: None,
            proposal_confidence_q: None,
            materialization_id: None,
            materialization_reason: String::new(),
            materialized_action_digest: None,
            admission_id: None,
            admission_reason: String::new(),
            execution_id: None,
            execution_result: String::new(),
        })
    }

    pub fn try_new_scored(
        identity: CognitiveIdentity,
        intent: UnifiedIntent,
        support: BoundedSupportSet,
        expected: ExpectedOutcome,
        probability: BoundedProbability,
        confidence: BoundedProbability,
    ) -> Result<Self, &'static str> {
        Self::try_new_scored_with_proposal(
            identity,
            intent,
            support,
            expected,
            probability,
            confidence,
            None,
        )
    }

    pub fn try_new_scored_with_proposal(
        identity: CognitiveIdentity,
        intent: UnifiedIntent,
        support: BoundedSupportSet,
        expected: ExpectedOutcome,
        probability: BoundedProbability,
        confidence: BoundedProbability,
        proposal_id: Option<ProposalId>,
    ) -> Result<Self, &'static str> {
        if proposal_id.is_some_and(|proposal| proposal.identity != identity) {
            return Err("proposal identity mismatch");
        }
        let mut context = Self::try_new(identity, intent, support, expected)?;
        context.proposal_probability_q = Some(quantize_probability(probability));
        context.proposal_confidence_q = Some(quantize_probability(confidence));
        context.proposal_id = proposal_id;
        Ok(context)
    }

    pub fn proposal_id(&self) -> Option<ProposalId> {
        self.proposal_id
    }

    pub fn proposal_probability(&self) -> Option<BoundedProbability> {
        self.proposal_probability_q.and_then(dequantize_probability)
    }

    pub fn proposal_confidence(&self) -> Option<BoundedProbability> {
        self.proposal_confidence_q.and_then(dequantize_probability)
    }

    pub fn materialization_id(&self) -> Option<u64> {
        self.materialization_id.filter(|id| *id != 0)
    }

    pub fn materialization_reason(&self) -> &str {
        self.materialization_reason.as_str()
    }

    pub fn bind_materialized_action(
        &mut self,
        action: &crate::engine::action_types::RootAction,
    ) -> bool {
        if self.materialization_id().is_none()
            || self.materialization_reason != "materialized"
            || !self.intent.verifies_root_projection(action)
        {
            return false;
        }
        let Some(digest) = Self::action_digest(action) else {
            return false;
        };
        if let Some(previous) = self.materialized_action_digest {
            return previous == digest;
        }
        self.materialized_action_digest = Some(digest);
        true
    }

    fn action_digest(action: &crate::engine::action_types::RootAction) -> Option<[u8; 32]> {
        Some(crate::engine::proof_chain::sha256(
            &action.canonical_bytes(),
        ))
    }

    pub fn verifies_materialized_action(
        &self,
        action: &crate::engine::action_types::RootAction,
    ) -> bool {
        self.materialization_id().is_some()
            && self.materialization_reason == "materialized"
            && self.intent.verifies_root_projection(action)
            && self.materialized_action_digest.is_some()
            && self.materialized_action_digest == Self::action_digest(action)
    }

    pub(crate) fn committed_action_digest(&self) -> Option<[u8; 32]> {
        self.materialized_action_digest
    }

    /// Attach the projection that already happened. Does not change the score.
    pub fn stamp_materialization(&mut self, id: u64, reason: &str) {
        if id == 0 || reason.is_empty() {
            return;
        }
        self.materialization_id = Some(id);
        self.materialization_reason = reason.to_string();
    }

    pub fn admission_id(&self) -> Option<u64> {
        self.admission_id.filter(|id| *id != 0)
    }

    pub fn admission_reason(&self) -> &str {
        self.admission_reason.as_str()
    }

    /// Attach the admission terminal. The first stamp wins so a later fallback
    /// cannot replace an explicit admit or block.
    pub fn stamp_admission(&mut self, id: u64, reason: &str) {
        if id == 0 || reason.is_empty() || self.admission_id.is_some() {
            return;
        }
        self.admission_id = Some(id);
        self.admission_reason = reason.to_string();
    }

    pub fn execution_id(&self) -> Option<u64> {
        self.execution_id.filter(|id| *id != 0)
    }

    pub fn execution_result(&self) -> &str {
        self.execution_result.as_str()
    }

    /// Attach the actuator result. The first stamp wins. This is not an effect.
    pub fn stamp_execution(&mut self, id: u64, result: &str) {
        if id == 0 || result.is_empty() || self.execution_id.is_some() {
            return;
        }
        self.execution_id = Some(id);
        self.execution_result = result.to_string();
    }

    pub fn sanitized(self) -> Option<Self> {
        if self
            .proposal_id
            .is_some_and(|proposal| proposal.identity != self.identity)
        {
            return None;
        }
        let materialization_id = self.materialization_id();
        let materialization_reason = self.materialization_reason.clone();
        let proposal_id = self.proposal_id;
        let admission_id = self.admission_id();
        let admission_reason = self.admission_reason.clone();
        let execution_id = self.execution_id();
        let execution_result = self.execution_result.clone();
        let mut rebuilt = match (self.proposal_probability_q, self.proposal_confidence_q) {
            (None, None) => {
                Self::try_new(self.identity, self.intent, self.support, self.expected).ok()
            }
            (Some(probability), Some(confidence)) => Self::try_new_scored(
                self.identity,
                self.intent,
                self.support,
                self.expected,
                dequantize_probability(probability)?,
                dequantize_probability(confidence)?,
            )
            .ok(),
            _ => None,
        }?;
        rebuilt.proposal_id = proposal_id;
        rebuilt.materialized_action_digest = self.materialized_action_digest;
        if let Some(id) = materialization_id {
            rebuilt.stamp_materialization(id, &materialization_reason);
        }
        if let Some(id) = admission_id {
            rebuilt.stamp_admission(id, &admission_reason);
        }
        if let Some(id) = execution_id {
            rebuilt.stamp_execution(id, &execution_result);
        }
        Some(rebuilt)
    }
}

/// Stable admission id for one materialization and its terminal reason.
/// Distinct reasons on the same projection do not share an id.
pub fn admission_id_for(materialization_id: u64, reason: &str) -> u64 {
    let mut mixed = materialization_id.wrapping_mul(0x9E37_79B1) ^ 0xA24B_AED3_96B7_0F1D;
    for byte in reason.bytes() {
        mixed = mixed.wrapping_mul(0x0000_0100_0000_01B3) ^ u64::from(byte);
    }
    if mixed == 0 {
        1
    } else {
        mixed
    }
}

/// Stable execution id for one admission and its actuator result.
/// Applied and failed do not share an id, and neither id is an effect.
pub fn execution_id_for(admission_id: u64, result: &str) -> u64 {
    let mut mixed = admission_id.wrapping_mul(0x9E37_79B1) ^ 0x6C62_272E_07BB_0142;
    for byte in result.bytes() {
        mixed = mixed.wrapping_mul(0x0000_0100_0000_01B3) ^ u64::from(byte);
    }
    if mixed == 0 {
        1
    } else {
        mixed
    }
}

/// Stamp one projection onto the matching context that does not yet have one.
///
/// The search covers the whole slice. A cursor that only moves forward would
/// discard every context it passed while looking for a later proposal.
pub fn stamp_materialization_for_proposal(
    contexts: &mut [CognitiveDecisionContext],
    proposal_id: ProposalId,
    materialization_id: u64,
    reason: &str,
) -> bool {
    let Some(context) = contexts.iter_mut().find(|context| {
        context.materialization_id().is_none() && context.proposal_id() == Some(proposal_id)
    }) else {
        return false;
    };
    context.stamp_materialization(materialization_id, reason);
    context.materialization_id() == Some(materialization_id)
}

/// Stamp the first unstamped context whose intent is the action's.
/// A context without a materialization id is left alone.
pub fn stamp_matching_admissions(
    contexts: &mut [CognitiveDecisionContext],
    admitted: &[RootAction],
    blocked: &[(RootAction, &'static str)],
) {
    for action in admitted {
        stamp_one_admission(contexts, action, "admitted");
    }
    for (action, reason) in blocked {
        stamp_one_admission(contexts, action, reason);
    }
}

fn stamp_one_admission(
    contexts: &mut [CognitiveDecisionContext],
    action: &RootAction,
    reason: &'static str,
) {
    let Ok(intent) = UnifiedIntent::from_root_action(action) else {
        return;
    };
    let Some(context) = contexts.iter_mut().find(|context| {
        context.admission_id().is_none() && context.intent.same_materialized_actuator(&intent)
    }) else {
        return;
    };
    let Some(materialization_id) = context.materialization_id() else {
        return;
    };
    context.stamp_admission(admission_id_for(materialization_id, reason), reason);
}

fn quantize_probability(probability: BoundedProbability) -> u16 {
    (probability.get() * COGNITIVE_PROBABILITY_SCALE).round() as u16
}

fn dequantize_probability(value: u16) -> Option<BoundedProbability> {
    if value > COGNITIVE_PROBABILITY_SCALE as u16 {
        return None;
    }
    BoundedProbability::try_new(value as f32 / COGNITIVE_PROBABILITY_SCALE).ok()
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActionNomination {
    pub identity: CognitiveIdentity,
    pub source: NominationSource,
    pub origin: EvidenceOrigin,
    pub intent: UnifiedIntent,
    pub expected: ExpectedOutcome,
    /// Calibrated prior that this concrete intent is the useful action for the
    /// nominated state. Each intent is an independent binary hypothesis.
    pub probability: BoundedProbability,
    /// Producer score before RLCD applies any conservative ceiling. This is the
    /// value persisted for later calibration/Brier scoring so Apollo never
    /// grades a prediction against a probability that its own memory already
    /// changed.
    pub producer_probability: BoundedProbability,
    /// Confidence in the nomination's probability before current-state
    /// freshness and generation authority are applied by the planner.
    pub confidence: BoundedProbability,
    /// Producer confidence before RLCD applies any conservative ceiling.
    pub producer_confidence: BoundedProbability,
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
        let prior = BoundedProbability::try_new(1.0 - uncertainty.get())?;
        Self::try_new_scored(
            identity,
            source,
            origin,
            intent,
            expected,
            prior,
            prior,
            uncertainty,
            tier,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn try_new_scored(
        identity: CognitiveIdentity,
        source: NominationSource,
        origin: EvidenceOrigin,
        intent: UnifiedIntent,
        expected: ExpectedOutcome,
        probability: BoundedProbability,
        confidence: BoundedProbability,
        uncertainty: BoundedProbability,
        tier: EvidenceTier,
    ) -> Result<Self, &'static str> {
        if expected.horizon_cycles == 0 {
            return Err("expected outcome horizon must be nonzero");
        }
        if origin.episode == 0 || origin.correlation_group == 0 {
            return Err("invalid evidence origin");
        }
        intent.validate()?;
        Ok(Self {
            identity,
            source,
            origin,
            intent,
            expected,
            probability,
            producer_probability: probability,
            confidence,
            producer_confidence: confidence,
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
    pub mechanical_exceptions: MechanicalExceptionCounts,
    pub nominations_dropped: usize,
}

/// Explicit inventory of action families that retain their independent
/// restorative or deterministic-maintenance authority outside Unified.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MechanicalExceptionCounts {
    pub restoration: u64,
    pub kernel_maintenance: u64,
    pub memory_policy: u64,
    pub service_recovery: u64,
    pub spotlight_policy: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MechanicalException {
    Restoration,
    KernelMaintenance,
    MemoryPolicy,
    ServiceRecovery,
    SpotlightPolicy,
}

pub fn mechanical_exception(action: &RootAction) -> Option<MechanicalException> {
    match action {
        RootAction::UnfreezeProcess { .. } => Some(MechanicalException::Restoration),
        RootAction::SetSysctl(_) => Some(MechanicalException::KernelMaintenance),
        RootAction::SetMemorystatus { .. } => Some(MechanicalException::MemoryPolicy),
        RootAction::QuarantineDaemon { .. } => Some(MechanicalException::ServiceRecovery),
        RootAction::ToggleSpotlight { .. } => Some(MechanicalException::SpotlightPolicy),
        RootAction::BoostProcess { .. }
        | RootAction::ThrottleProcess { .. }
        | RootAction::FreezeProcess { .. }
        | RootAction::SetThreadQoS { .. } => None,
    }
}

impl MechanicalExceptionCounts {
    pub fn record(&mut self, action: &RootAction) {
        let Some(exception) = mechanical_exception(action) else {
            return;
        };
        let counter = match exception {
            MechanicalException::Restoration => &mut self.restoration,
            MechanicalException::KernelMaintenance => &mut self.kernel_maintenance,
            MechanicalException::MemoryPolicy => &mut self.memory_policy,
            MechanicalException::ServiceRecovery => &mut self.service_recovery,
            MechanicalException::SpotlightPolicy => &mut self.spotlight_policy,
        };
        *counter = counter.saturating_add(1);
    }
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
                AccumulatedAction::Adaptive(nomination) => {
                    if output.nominations.len() < MAX_ADAPTIVE_ENTRIES_PER_CYCLE {
                        output.nominations.push(nomination);
                    } else {
                        output.nominations_dropped = output.nominations_dropped.saturating_add(1);
                    }
                }
                AccumulatedAction::Mechanical { action, context } => {
                    if let Some(nomination) =
                        legacy_adaptive_nomination(&action, context, identity, episode)
                    {
                        if output.nominations.len() < MAX_ADAPTIVE_ENTRIES_PER_CYCLE {
                            output.nominations.push(nomination);
                        } else {
                            output.nominations_dropped =
                                output.nominations_dropped.saturating_add(1);
                        }
                    } else if is_legacy_adaptive_root_action(&action) {
                        // A malformed/missing identity must never turn an
                        // ordinary adaptive action into a mechanical bypass.
                        output.nominations_dropped = output.nominations_dropped.saturating_add(1);
                    } else {
                        output.mechanical_exceptions.record(&action);
                        output.mechanical.push((action, context));
                    }
                }
            }
        }
        output
    }
}

pub fn is_legacy_adaptive_root_action(action: &RootAction) -> bool {
    matches!(
        action,
        RootAction::BoostProcess { .. }
            | RootAction::ThrottleProcess { .. }
            | RootAction::FreezeProcess { .. }
            | RootAction::SetThreadQoS { .. }
    )
}

fn legacy_adaptive_nomination(
    action: &RootAction,
    context: EmitContext,
    identity: CognitiveIdentity,
    episode: u64,
) -> Option<ActionNomination> {
    if episode == 0 || !is_legacy_adaptive_root_action(action) {
        return None;
    }
    let (objective, direction) = match action {
        RootAction::BoostProcess { .. } => {
            (ActuatorObjective::Responsiveness, OutcomeDirection::Improve)
        }
        RootAction::SetThreadQoS { tier, .. } if tier == "interactive" => {
            (ActuatorObjective::Responsiveness, OutcomeDirection::Improve)
        }
        RootAction::SetThreadQoS { .. } => {
            (ActuatorObjective::Efficiency, OutcomeDirection::Improve)
        }
        RootAction::ThrottleProcess { .. } => {
            (ActuatorObjective::PressureRelief, OutcomeDirection::Improve)
        }
        RootAction::FreezeProcess { .. } => {
            (ActuatorObjective::PressureRelief, OutcomeDirection::Improve)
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
        producer_uncertainty(context),
        EvidenceTier::Bronze,
    )
    .ok()
}

fn producer_uncertainty(context: EmitContext) -> BoundedProbability {
    let uncertainty = match context.producer_probability {
        Some(probability) if probability.is_finite() && (0.0..=1.0).contains(&probability) => {
            1.0 - probability
        }
        _ => 0.3,
    };
    BoundedProbability::try_new(uncertainty).unwrap_or_else(|_| {
        BoundedProbability::try_new(0.3).expect("legacy uncertainty prior is bounded")
    })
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

//! Capability-aware separation between build acceleration and memory defense.

use serde::{Deserialize, Serialize};

use crate::engine::memory_regime::{MemoryRegime, MemoryRegimeEvidence};

const GIB: u64 = 1024 * 1024 * 1024;
const SMALL_HOST_MAX_BYTES: u64 = 10 * GIB;
const SMALL_HOST_LIMITED_PRESSURE: f64 = 0.45;
const LARGE_HOST_LIMITED_PRESSURE: f64 = 0.55;
const BLOCKED_PRESSURE: f64 = 0.65;
const BLOCKED_SWAP_GROWTH_FRACTION_PER_MINUTE: f64 = 0.001;
const BLOCKED_VM_WORK_SATURATION: f64 = 0.50;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum BuildAccelerationMode {
    Open,
    Limited,
    Blocked,
}

impl BuildAccelerationMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Limited => "limited",
            Self::Blocked => "blocked",
        }
    }

    pub const fn allows_lease(self) -> bool {
        !matches!(self, Self::Blocked)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum BuildDefenseMode {
    Normal,
    Guarded,
    Critical,
}

impl BuildDefenseMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::Guarded => "guarded",
            Self::Critical => "critical",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum BuildResourceReason {
    HealthyHeadroom,
    UnknownCapacity,
    ReducedHeadroom,
    EvidenceUnavailable,
    MemoryRecovering,
    MemoryBuilding,
    MemoryContended,
    PressureCritical,
    SwapGrowing,
    RefaultSaturated,
    ThermalConstrained,
    InvalidInput,
}

impl BuildResourceReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::HealthyHeadroom => "healthy-headroom",
            Self::UnknownCapacity => "unknown-capacity",
            Self::ReducedHeadroom => "reduced-headroom",
            Self::EvidenceUnavailable => "evidence-unavailable",
            Self::MemoryRecovering => "memory-recovering",
            Self::MemoryBuilding => "memory-building",
            Self::MemoryContended => "memory-contended",
            Self::PressureCritical => "pressure-critical",
            Self::SwapGrowing => "swap-growing",
            Self::RefaultSaturated => "refault-saturated",
            Self::ThermalConstrained => "thermal-constrained",
            Self::InvalidInput => "invalid-input",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildResourceDecision {
    pub acceleration: BuildAccelerationMode,
    pub defense: BuildDefenseMode,
    pub max_accelerated_members: u8,
    pub reason: BuildResourceReason,
}

impl BuildResourceDecision {
    pub const fn conservative() -> Self {
        Self {
            acceleration: BuildAccelerationMode::Limited,
            defense: BuildDefenseMode::Guarded,
            max_accelerated_members: 1,
            reason: BuildResourceReason::EvidenceUnavailable,
        }
    }

    const fn blocked(defense: BuildDefenseMode, reason: BuildResourceReason) -> Self {
        Self {
            acceleration: BuildAccelerationMode::Blocked,
            defense,
            max_accelerated_members: 0,
            reason,
        }
    }

    const fn limited(reason: BuildResourceReason) -> Self {
        Self {
            acceleration: BuildAccelerationMode::Limited,
            defense: BuildDefenseMode::Guarded,
            max_accelerated_members: 1,
            reason,
        }
    }
}

impl Default for BuildResourceDecision {
    fn default() -> Self {
        Self::conservative()
    }
}

#[derive(Debug, Clone, Copy)]
pub struct BuildResourceInput<'a> {
    pub physical_memory_bytes: Option<u64>,
    pub memory_pressure: f64,
    pub thermal_constrained: bool,
    pub memory_evidence: Option<&'a MemoryRegimeEvidence>,
}

pub struct BuildResourcePolicy;

impl BuildResourcePolicy {
    pub fn evaluate(input: BuildResourceInput<'_>) -> BuildResourceDecision {
        if !input.memory_pressure.is_finite() || !(0.0..=1.0).contains(&input.memory_pressure) {
            return BuildResourceDecision::blocked(
                BuildDefenseMode::Guarded,
                BuildResourceReason::InvalidInput,
            );
        }
        if input.thermal_constrained {
            return BuildResourceDecision::blocked(
                BuildDefenseMode::Guarded,
                BuildResourceReason::ThermalConstrained,
            );
        }

        let Some(memory) = input.memory_evidence else {
            return BuildResourceDecision::conservative();
        };
        if !memory_values_valid(memory) {
            return BuildResourceDecision::blocked(
                BuildDefenseMode::Guarded,
                BuildResourceReason::InvalidInput,
            );
        }
        if memory.confidence <= 0.0 || memory.regime == MemoryRegime::Unknown {
            return BuildResourceDecision::conservative();
        }
        if matches!(
            memory.regime,
            MemoryRegime::Contended | MemoryRegime::Crisis
        ) {
            return BuildResourceDecision::blocked(
                BuildDefenseMode::Critical,
                BuildResourceReason::MemoryContended,
            );
        }
        if memory
            .vm_work_saturation
            .is_some_and(|value| value >= BLOCKED_VM_WORK_SATURATION)
        {
            return BuildResourceDecision::blocked(
                BuildDefenseMode::Critical,
                BuildResourceReason::RefaultSaturated,
            );
        }
        if memory.sustained
            && memory.adverse_flow
            && memory.swap_growth_fraction_per_minute >= BLOCKED_SWAP_GROWTH_FRACTION_PER_MINUTE
        {
            return BuildResourceDecision::blocked(
                BuildDefenseMode::Critical,
                BuildResourceReason::SwapGrowing,
            );
        }
        if input.memory_pressure >= BLOCKED_PRESSURE {
            return BuildResourceDecision::blocked(
                BuildDefenseMode::Critical,
                BuildResourceReason::PressureCritical,
            );
        }
        match memory.regime {
            MemoryRegime::Building => {
                return BuildResourceDecision::limited(BuildResourceReason::MemoryBuilding);
            }
            MemoryRegime::Recovering => {
                return BuildResourceDecision::limited(BuildResourceReason::MemoryRecovering);
            }
            MemoryRegime::Unknown
            | MemoryRegime::Calm
            | MemoryRegime::Contended
            | MemoryRegime::Crisis => {}
        }

        let capacity = observed_capacity(input.physical_memory_bytes);
        let limited_pressure = if capacity.is_some_and(|bytes| bytes <= SMALL_HOST_MAX_BYTES) {
            SMALL_HOST_LIMITED_PRESSURE
        } else {
            LARGE_HOST_LIMITED_PRESSURE
        };
        if input.memory_pressure >= limited_pressure {
            return BuildResourceDecision::limited(BuildResourceReason::ReducedHeadroom);
        }

        match capacity {
            Some(bytes) if bytes <= SMALL_HOST_MAX_BYTES => BuildResourceDecision {
                acceleration: BuildAccelerationMode::Open,
                defense: BuildDefenseMode::Normal,
                max_accelerated_members: 2,
                reason: BuildResourceReason::HealthyHeadroom,
            },
            Some(_) => BuildResourceDecision {
                acceleration: BuildAccelerationMode::Open,
                defense: BuildDefenseMode::Normal,
                max_accelerated_members: 4,
                reason: BuildResourceReason::HealthyHeadroom,
            },
            None => BuildResourceDecision {
                acceleration: BuildAccelerationMode::Open,
                defense: BuildDefenseMode::Normal,
                max_accelerated_members: 1,
                reason: BuildResourceReason::UnknownCapacity,
            },
        }
    }
}

fn observed_capacity(bytes: Option<u64>) -> Option<u64> {
    bytes.filter(|value| (GIB..=1024 * GIB).contains(value))
}

fn memory_values_valid(memory: &MemoryRegimeEvidence) -> bool {
    memory.confidence.is_finite()
        && memory.normalized_score.is_finite()
        && memory.swap_fraction_of_ram.is_finite()
        && memory.swap_growth_fraction_per_minute.is_finite()
        && memory.vm_work_saturation.is_none_or(f64::is_finite)
}

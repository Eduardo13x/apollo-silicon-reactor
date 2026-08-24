use apollo_engine::engine::build_resource_policy::{
    BuildAccelerationMode, BuildDefenseMode, BuildResourceInput, BuildResourcePolicy,
    BuildResourceReason,
};
use apollo_engine::engine::memory_regime::{MemoryRegime, MemoryRegimeEvidence};

const GIB: u64 = 1024 * 1024 * 1024;

fn evidence(regime: MemoryRegime) -> MemoryRegimeEvidence {
    MemoryRegimeEvidence {
        regime,
        generation: 7,
        confidence: 1.0,
        normalized_score: 0.2,
        swap_fraction_of_ram: 0.0,
        swap_growth_fraction_per_minute: 0.0,
        adverse_flow: false,
        sustained: true,
        vm_work_saturation: Some(0.1),
    }
}

fn decide(
    ram: Option<u64>,
    pressure: f64,
    thermal: bool,
    evidence: Option<&MemoryRegimeEvidence>,
) -> apollo_engine::engine::build_resource_policy::BuildResourceDecision {
    BuildResourcePolicy::evaluate(BuildResourceInput {
        physical_memory_bytes: ram,
        memory_pressure: pressure,
        thermal_constrained: thermal,
        memory_evidence: evidence,
    })
}

#[test]
fn calm_eight_gib_build_uses_two_member_acceleration_without_global_defense() {
    let memory = evidence(MemoryRegime::Calm);
    let decision = decide(Some(8 * GIB), 0.30, false, Some(&memory));

    assert_eq!(decision.acceleration, BuildAccelerationMode::Open);
    assert_eq!(decision.defense, BuildDefenseMode::Normal);
    assert_eq!(decision.max_accelerated_members, 2);
    assert_eq!(decision.reason, BuildResourceReason::HealthyHeadroom);
}

#[test]
fn calm_sixteen_gib_build_uses_four_member_acceleration() {
    let memory = evidence(MemoryRegime::Calm);
    let decision = decide(Some(16 * GIB), 0.40, false, Some(&memory));

    assert_eq!(decision.acceleration, BuildAccelerationMode::Open);
    assert_eq!(decision.max_accelerated_members, 4);
}

#[test]
fn unknown_capacity_never_opens_more_than_one_member() {
    let memory = evidence(MemoryRegime::Calm);
    let decision = decide(None, 0.30, false, Some(&memory));

    assert_eq!(decision.acceleration, BuildAccelerationMode::Open);
    assert_eq!(decision.max_accelerated_members, 1);
    assert_eq!(decision.reason, BuildResourceReason::UnknownCapacity);
}

#[test]
fn reduced_headroom_limits_small_host_to_coordinator_only() {
    let memory = evidence(MemoryRegime::Calm);
    let decision = decide(Some(8 * GIB), 0.48, false, Some(&memory));

    assert_eq!(decision.acceleration, BuildAccelerationMode::Limited);
    assert_eq!(decision.defense, BuildDefenseMode::Guarded);
    assert_eq!(decision.max_accelerated_members, 1);
    assert_eq!(decision.reason, BuildResourceReason::ReducedHeadroom);
}

#[test]
fn sustained_swap_growth_blocks_acceleration_and_selects_memory_defense() {
    let mut memory = evidence(MemoryRegime::Building);
    memory.adverse_flow = true;
    memory.swap_growth_fraction_per_minute = 0.001;
    let decision = decide(Some(16 * GIB), 0.50, false, Some(&memory));

    assert_eq!(decision.acceleration, BuildAccelerationMode::Blocked);
    assert_eq!(decision.defense, BuildDefenseMode::Critical);
    assert_eq!(decision.max_accelerated_members, 0);
    assert_eq!(decision.reason, BuildResourceReason::SwapGrowing);
}

#[test]
fn contended_memory_blocks_build_acceleration() {
    let memory = evidence(MemoryRegime::Contended);
    let decision = decide(Some(16 * GIB), 0.68, false, Some(&memory));

    assert_eq!(decision.acceleration, BuildAccelerationMode::Blocked);
    assert_eq!(decision.defense, BuildDefenseMode::Critical);
    assert_eq!(decision.reason, BuildResourceReason::MemoryContended);
}

#[test]
fn high_refault_saturation_blocks_even_before_pressure_level_rises() {
    let mut memory = evidence(MemoryRegime::Calm);
    memory.vm_work_saturation = Some(0.50);
    let decision = decide(Some(16 * GIB), 0.42, false, Some(&memory));

    assert_eq!(decision.acceleration, BuildAccelerationMode::Blocked);
    assert_eq!(decision.defense, BuildDefenseMode::Critical);
    assert_eq!(decision.reason, BuildResourceReason::RefaultSaturated);
}

#[test]
fn thermal_constraint_blocks_acceleration_without_requesting_aggressive_defense() {
    let memory = evidence(MemoryRegime::Calm);
    let decision = decide(Some(16 * GIB), 0.30, true, Some(&memory));

    assert_eq!(decision.acceleration, BuildAccelerationMode::Blocked);
    assert_eq!(decision.defense, BuildDefenseMode::Guarded);
    assert_eq!(decision.reason, BuildResourceReason::ThermalConstrained);
}

#[test]
fn missing_memory_evidence_is_conservative_and_bounded() {
    let decision = decide(Some(16 * GIB), 0.30, false, None);

    assert_eq!(decision.acceleration, BuildAccelerationMode::Limited);
    assert_eq!(decision.defense, BuildDefenseMode::Guarded);
    assert_eq!(decision.max_accelerated_members, 1);
    assert_eq!(decision.reason, BuildResourceReason::EvidenceUnavailable);
}

#[test]
fn non_finite_pressure_blocks_instead_of_looking_calm() {
    let memory = evidence(MemoryRegime::Calm);
    let decision = decide(Some(16 * GIB), f64::NAN, false, Some(&memory));

    assert_eq!(decision.acceleration, BuildAccelerationMode::Blocked);
    assert_eq!(decision.defense, BuildDefenseMode::Guarded);
    assert_eq!(decision.reason, BuildResourceReason::InvalidInput);
}

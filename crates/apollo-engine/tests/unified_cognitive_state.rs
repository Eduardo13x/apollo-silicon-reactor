use apollo_engine::engine::capability_graph::{
    CapabilityGraph, CapabilityId, CapabilityNode, CapabilityState, CapacityUnit,
};
use apollo_engine::engine::cognitive_model::SharedZ;
use apollo_engine::engine::rsi::GenerationId;
use apollo_engine::engine::unified_cognitive_state::{
    LearnedProjection, RegionInput, SignalFreshness, StateError, SystemDomain, UnifiedState,
    UnifiedStateInputs, LEARNED_PROJECTION_SCHEMA_VERSION, MAX_REGION_DIMENSIONS,
    UNIFIED_STATE_SCHEMA_VERSION,
};
use apollo_engine::engine::world_state::{FeatureStore, WorldIdentity, WorldStateSnapshot};

fn snapshot(capability_revision: u64) -> WorldStateSnapshot {
    WorldStateSnapshot::new(
        WorldIdentity {
            daemon_epoch: 7,
            revision: 11,
            workload_id: 3,
            capability_revision,
            thermal_revision: 2,
            process_revision: 5,
            session_revision: 13,
            kill_switch: false,
            sleeping: false,
        },
        19,
        FeatureStore::try_new(1, vec![0.2, 0.4, 0.6]).expect("features"),
    )
    .expect("world snapshot")
}

fn capabilities(revision: u64) -> CapabilityGraph {
    CapabilityGraph::try_new(
        revision,
        "simulated",
        vec![CapabilityNode::capacity(
            CapabilityId::CpuInteractive,
            CapabilityState::Verified,
            Some(4),
            CapacityUnit::Workers,
        )],
    )
    .expect("capability graph")
}

fn inputs() -> UnifiedStateInputs {
    UnifiedStateInputs {
        generation: GenerationId(4),
        memory: RegionInput::fresh(vec![0.25, 0.5]),
        ..UnifiedStateInputs::default()
    }
}

#[test]
fn state_rejects_a_snapshot_from_another_capability_revision() {
    let err = UnifiedState::encode(&snapshot(7), &capabilities(8), inputs()).unwrap_err();
    assert_eq!(err, StateError::CapabilityRevisionMismatch);
}

#[test]
fn unavailable_sensor_is_typed_not_zero_filled() {
    let state = UnifiedState::encode(
        &snapshot(7),
        &capabilities(7),
        UnifiedStateInputs {
            generation: GenerationId(4),
            memory: RegionInput::unavailable(),
            ..UnifiedStateInputs::default()
        },
    )
    .expect("typed missing sensor state");

    assert_eq!(state.freshness.memory, SignalFreshness::Unavailable);
    assert!(!state.memory.available());
    assert!(state.memory.values().is_empty());
    assert!(state.uncertainty.memory > 0.0);
}

#[test]
fn nonfinite_region_values_are_rejected_before_they_reach_the_model() {
    let err = UnifiedState::encode(
        &snapshot(7),
        &capabilities(7),
        UnifiedStateInputs {
            generation: GenerationId(4),
            visual: RegionInput::fresh(vec![f32::NAN]),
            ..UnifiedStateInputs::default()
        },
    )
    .unwrap_err();

    assert_eq!(err, StateError::NonFiniteRegion("visual"));
}

#[test]
fn out_of_range_semantic_values_are_rejected_before_they_reach_the_model() {
    let err = UnifiedState::encode(
        &snapshot(7),
        &capabilities(7),
        UnifiedStateInputs {
            generation: GenerationId(4),
            io_network: RegionInput::fresh(vec![1.01]),
            ..UnifiedStateInputs::default()
        },
    )
    .unwrap_err();

    assert_eq!(err, StateError::OutOfRangeRegion("io_network"));
}

#[test]
fn thermal_observation_is_optional_validated_and_independent_of_gpu_activity() {
    for value in [None, Some(0.0), Some(0.9)] {
        let state = UnifiedState::encode(
            &snapshot(7),
            &capabilities(7),
            UnifiedStateInputs {
                thermal_pressure: value,
                energy_thermal: RegionInput::fresh(vec![0.95]),
                ..inputs()
            },
        )
        .unwrap();
        assert_eq!(state.thermal_pressure(), value);
    }
    for value in [f32::NAN, f32::INFINITY, -0.1, 1.1] {
        assert!(UnifiedState::encode(
            &snapshot(7),
            &capabilities(7),
            UnifiedStateInputs {
                thermal_pressure: Some(value),
                ..inputs()
            }
        )
        .is_err());
    }
}

#[test]
fn systemic_diagnosis_reads_values_without_turning_missing_regions_into_zeroes() {
    let state = UnifiedState::encode(
        &snapshot(7),
        &capabilities(7),
        UnifiedStateInputs {
            generation: GenerationId(4),
            workload: RegionInput::fresh(vec![0.20, 0.10]),
            scheduling: RegionInput::fresh(vec![0.40]),
            visual: RegionInput::fresh(vec![0.70]),
            memory: RegionInput::unavailable(),
            self_performance: RegionInput::fresh(vec![0.90]),
            ..UnifiedStateInputs::default()
        },
    )
    .expect("systemic state");

    let diagnosis = state.systemic_diagnosis();
    assert_eq!(state.schema_version, UNIFIED_STATE_SCHEMA_VERSION);
    assert_eq!(diagnosis.dominant, Some(SystemDomain::Visual));
    assert!((diagnosis.host_demand - 0.70).abs() < 1.0e-6);
    assert!((diagnosis.self_cost - 0.90).abs() < 1.0e-6);
    assert_eq!(diagnosis.observed_domains, 3);
    assert_eq!(state.freshness.memory, SignalFreshness::Unavailable);
}

#[test]
fn learned_projection_requires_its_own_schema_and_fixed_bound() {
    let wrong_schema = UnifiedState::encode(
        &snapshot(7),
        &capabilities(7),
        UnifiedStateInputs {
            generation: GenerationId(4),
            learned: Some(LearnedProjection {
                schema_version: LEARNED_PROJECTION_SCHEMA_VERSION + 1,
                values: vec![0.1; 16],
            }),
            ..UnifiedStateInputs::default()
        },
    )
    .unwrap_err();
    assert_eq!(wrong_schema, StateError::LearnedSchemaMismatch);

    let oversized = UnifiedState::encode(
        &snapshot(7),
        &capabilities(7),
        UnifiedStateInputs {
            generation: GenerationId(4),
            scheduling: RegionInput::fresh(vec![0.1; MAX_REGION_DIMENSIONS + 1]),
            ..UnifiedStateInputs::default()
        },
    )
    .unwrap_err();
    assert_eq!(oversized, StateError::RegionTooLarge("scheduling"));
}

#[test]
fn legacy_projection_can_only_read_the_single_encoded_state() {
    let state = UnifiedState::encode(
        &snapshot(7),
        &capabilities(7),
        UnifiedStateInputs {
            generation: GenerationId(4),
            learned: Some(LearnedProjection::jepa([-0.25; 16])),
            legacy: apollo_engine::engine::unified_cognitive_state::LegacyCoreSignals {
                pressure: Some(0.2),
                ram_occupancy: Some(0.5),
                compressor: Some(0.1),
            },
            ..UnifiedStateInputs::default()
        },
    )
    .expect("valid unified state");

    let projected = SharedZ::from_unified(&state);
    assert_eq!(projected.pressure, 0.2);
    assert_eq!(projected.ram_occupancy, 0.5);
    assert_eq!(projected.compressor, 0.1);
    assert_eq!(projected.jepa, Some([-0.25; 16]));
}

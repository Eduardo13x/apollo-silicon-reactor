//! C05 — overhead / runtime budget contracts.

use apollo_engine::engine::recovery_budget::{
    combine_overhead_reports, measure_overhead_fixture, validate_profile, OverheadMode,
    RuntimeProfile, ValidationResult,
};
use std::fs;
use std::path::PathBuf;

fn load_profile() -> RuntimeProfile {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../config/apollo/profiles/m4-16g-balanced-v1.json");
    let v: serde_json::Value = serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap();
    RuntimeProfile {
        profile_id: v["profile_id"].as_str().unwrap().into(),
        schema_version: v["schema_version"].as_str().unwrap().into(),
        workload: v["workload"].as_str().unwrap().into(),
        objectives: apollo_engine::engine::recovery_budget::ProfileObjectives {
            ais_floor: v["objectives"]["ais_floor"].as_f64().unwrap(),
            cycle_p95_ms_max: v["objectives"]["cycle_p95_ms_max"].as_f64().unwrap(),
            memory_pressure_soft_max: v["objectives"]["memory_pressure_soft_max"]
                .as_f64()
                .unwrap(),
        },
        resource_budget: apollo_engine::engine::recovery_budget::ResourceBudget {
            daemon_cpu_ratio_01_max: v["resource_budget"]["daemon_cpu_ratio_01_max"]
                .as_f64()
                .unwrap(),
            teacher_queue_depth_max: v["resource_budget"]["teacher_queue_depth_max"]
                .as_u64()
                .unwrap() as u32,
            experience_records_max: v["resource_budget"]["experience_records_max"]
                .as_u64()
                .unwrap() as u32,
        },
    }
}

#[test]
fn versioned_profile_validates() {
    let p = load_profile();
    assert_eq!(validate_profile(&p), ValidationResult::Ok);
    assert_eq!(p.profile_id, "m4-16g-balanced-v1");
}

#[test]
fn distinct_workloads_do_not_combine() {
    let p = load_profile();
    let a = measure_overhead_fixture("interactive-dev", OverheadMode::Observe, &p, &[1.0]);
    let b = measure_overhead_fixture("compile-heavy", OverheadMode::Observe, &p, &[1.1]);
    let err = combine_overhead_reports(&[a, b]).unwrap_err();
    assert!(err.contains("workloads"));
}

#[test]
fn zero_energy_samples_not_evaluable() {
    let p = load_profile();
    let r = measure_overhead_fixture("interactive-dev", OverheadMode::Active, &p, &[]);
    assert!(!r.energy_evaluable);
    assert!(r.energy_watts.is_none());
}

#[test]
fn same_workload_modes_disabled_observe_active_are_distinct() {
    let p = load_profile();
    let d = measure_overhead_fixture("interactive-dev", OverheadMode::Disabled, &p, &[1.0]);
    let o = measure_overhead_fixture("interactive-dev", OverheadMode::Observe, &p, &[1.0]);
    let err = combine_overhead_reports(&[d, o]).unwrap_err();
    assert!(err.contains("modes"));
}

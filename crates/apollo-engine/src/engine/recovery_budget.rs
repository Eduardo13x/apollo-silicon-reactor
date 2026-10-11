//! Runtime budget / overhead measurement contracts (plan C05).

use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RuntimeProfile {
    pub profile_id: String,
    pub schema_version: String,
    pub workload: String,
    pub objectives: ProfileObjectives,
    pub resource_budget: ResourceBudget,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProfileObjectives {
    pub ais_floor: f64,
    pub cycle_p95_ms_max: f64,
    pub memory_pressure_soft_max: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResourceBudget {
    pub daemon_cpu_ratio_01_max: f64,
    pub teacher_queue_depth_max: u32,
    pub experience_records_max: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ValidationResult {
    Ok,
    Err(String),
}

pub fn validate_profile(p: &RuntimeProfile) -> ValidationResult {
    if p.profile_id.is_empty() || p.schema_version != "v1" {
        return ValidationResult::Err("profile_id/schema".into());
    }
    if p.workload.is_empty() {
        return ValidationResult::Err("workload required".into());
    }
    if !(0.0..=1.0).contains(&p.resource_budget.daemon_cpu_ratio_01_max) {
        return ValidationResult::Err("cpu budget out of range".into());
    }
    ValidationResult::Ok
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum OverheadMode {
    Disabled,
    Observe,
    Active,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OverheadReport {
    pub profile_id: String,
    pub workload: String,
    pub mode: OverheadMode,
    pub daemon_cpu_ratio_01: Option<f64>,
    pub cycle_latency_ms: Option<f64>,
    pub energy_watts: Option<f64>,
    pub energy_evaluable: bool,
    pub sample_count: u64,
}

/// Reports with different workloads must not be combined into one mean.
pub fn combine_overhead_reports(reports: &[OverheadReport]) -> Result<OverheadReport, String> {
    if reports.is_empty() {
        return Err("no reports".into());
    }
    let workloads: BTreeSet<_> = reports.iter().map(|r| r.workload.as_str()).collect();
    if workloads.len() != 1 {
        return Err(format!(
            "refusing to combine distinct workloads: {workloads:?}"
        ));
    }
    let profiles: BTreeSet<_> = reports.iter().map(|r| r.profile_id.as_str()).collect();
    if profiles.len() != 1 {
        return Err("refusing to combine distinct profiles".into());
    }
    let modes: BTreeSet<_> = reports.iter().map(|r| format!("{:?}", r.mode)).collect();
    if modes.len() != 1 {
        return Err("refusing to combine distinct modes".into());
    }
    let sample_count: u64 = reports.iter().map(|r| r.sample_count).sum();
    if sample_count == 0 || reports.iter().any(|r| !r.energy_evaluable) {
        return Ok(OverheadReport {
            profile_id: reports[0].profile_id.clone(),
            workload: reports[0].workload.clone(),
            mode: reports[0].mode,
            daemon_cpu_ratio_01: mean_opt(reports.iter().filter_map(|r| r.daemon_cpu_ratio_01)),
            cycle_latency_ms: mean_opt(reports.iter().filter_map(|r| r.cycle_latency_ms)),
            energy_watts: None,
            energy_evaluable: false,
            sample_count,
        });
    }
    Ok(OverheadReport {
        profile_id: reports[0].profile_id.clone(),
        workload: reports[0].workload.clone(),
        mode: reports[0].mode,
        daemon_cpu_ratio_01: mean_opt(reports.iter().filter_map(|r| r.daemon_cpu_ratio_01)),
        cycle_latency_ms: mean_opt(reports.iter().filter_map(|r| r.cycle_latency_ms)),
        energy_watts: mean_opt(reports.iter().filter_map(|r| r.energy_watts)),
        energy_evaluable: true,
        sample_count,
    })
}

fn mean_opt(iter: impl Iterator<Item = f64>) -> Option<f64> {
    let v: Vec<f64> = iter.collect();
    if v.is_empty() {
        None
    } else {
        Some(v.iter().sum::<f64>() / v.len() as f64)
    }
}

pub fn measure_overhead_fixture(
    workload: &str,
    mode: OverheadMode,
    profile: &RuntimeProfile,
    energy_samples_w: &[f64],
) -> OverheadReport {
    let energy_evaluable =
        !energy_samples_w.is_empty() && energy_samples_w.iter().all(|v| v.is_finite());
    OverheadReport {
        profile_id: profile.profile_id.clone(),
        workload: workload.to_string(),
        mode,
        daemon_cpu_ratio_01: Some(0.01),
        cycle_latency_ms: Some(40.0),
        energy_watts: if energy_evaluable {
            Some(energy_samples_w.iter().sum::<f64>() / energy_samples_w.len() as f64)
        } else {
            None
        },
        energy_evaluable,
        sample_count: energy_samples_w.len() as u64,
    }
}

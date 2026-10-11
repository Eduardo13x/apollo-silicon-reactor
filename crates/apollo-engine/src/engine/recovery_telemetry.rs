//! Recovery telemetry helpers (plan C03).
//!
//! Pure functions for identity, signal freshness, and CPU/energy framing.
//! Ordinary tests use fixtures only — no live mutation.

use crate::engine::recovery_contracts::{MetricState, MetricUnit, MetricValue};

/// Process identity including boot epoch (PID alone is never enough).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopedProcessIdentity {
    pub boot_id: String,
    pub pid: u32,
    pub start_sec: u64,
    pub start_usec: u64,
    pub executable: String,
    pub application_id: Option<String>,
}

/// Same process iff boot + pid + start_time match. Recycled PID fails.
pub fn same_process(a: &ScopedProcessIdentity, b: &ScopedProcessIdentity) -> bool {
    a.boot_id == b.boot_id
        && a.pid == b.pid
        && a.start_sec == b.start_sec
        && a.start_usec == b.start_usec
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignalFreshness {
    Valid,
    Missing,
    Stale,
    Unsupported,
    Error,
}

#[derive(Debug, Clone)]
pub struct FreshnessProfile {
    /// Max age for a VALID reading of this metric class (monotonic ns).
    pub max_age_ns: u64,
}

pub fn freshness(
    metric: &MetricValue,
    now_monotonic_ns: u64,
    profile: &FreshnessProfile,
) -> SignalFreshness {
    match metric.state {
        MetricState::Missing => SignalFreshness::Missing,
        MetricState::Unsupported => SignalFreshness::Unsupported,
        MetricState::Error => SignalFreshness::Error,
        MetricState::Stale => SignalFreshness::Stale,
        MetricState::Valid => {
            if metric.monotonic_ts_ns > now_monotonic_ns {
                // UTC/monotonic jump or bad stamp — treat as error, not valid.
                return SignalFreshness::Error;
            }
            let age = now_monotonic_ns.saturating_sub(metric.monotonic_ts_ns);
            if age > profile.max_age_ns {
                SignalFreshness::Stale
            } else {
                SignalFreshness::Valid
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct RecoverySnapshot {
    pub snapshot_id: String,
    pub boot_id: String,
    pub sequence: u64,
    pub monotonic_ns: u64,
    pub utc: String,
    pub context_epoch: u64,
    pub metrics: Vec<MetricValue>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SnapshotReject {
    RequiredSignalNotValid {
        metric_id: String,
        state: SignalFreshness,
    },
    BootMismatch,
    EmptySnapshotId,
}

/// Reject snapshots that look recent but carry a required signal that is not VALID.
pub fn validate_snapshot_for_action(
    snap: &RecoverySnapshot,
    required_metric_ids: &[&str],
    profiles: &[(String, FreshnessProfile)],
    expected_boot_id: &str,
) -> Result<(), SnapshotReject> {
    if snap.snapshot_id.is_empty() {
        return Err(SnapshotReject::EmptySnapshotId);
    }
    if snap.boot_id != expected_boot_id {
        return Err(SnapshotReject::BootMismatch);
    }
    for id in required_metric_ids {
        let metric = snap.metrics.iter().find(|m| m.metric_id == *id);
        let Some(metric) = metric else {
            return Err(SnapshotReject::RequiredSignalNotValid {
                metric_id: (*id).to_string(),
                state: SignalFreshness::Missing,
            });
        };
        let profile = profiles
            .iter()
            .find(|(k, _)| k == id)
            .map(|(_, p)| p.clone())
            .unwrap_or(FreshnessProfile {
                max_age_ns: 5_000_000_000,
            });
        let state = freshness(metric, snap.monotonic_ns, &profile);
        if state != SignalFreshness::Valid {
            return Err(SnapshotReject::RequiredSignalNotValid {
                metric_id: (*id).to_string(),
                state,
            });
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CpuDenominator {
    OneCore,
    TotalCapacity,
}

#[derive(Debug, Clone, PartialEq)]
pub struct NormalizedCpu {
    pub ratio_01: f64,
    pub denominator: CpuDenominator,
    pub core_count_used: u32,
}

pub fn normalize_cpu(
    raw_percent_sum: f64,
    cores: u32,
    denominator: CpuDenominator,
) -> Option<NormalizedCpu> {
    if cores == 0 || !raw_percent_sum.is_finite() || raw_percent_sum < 0.0 {
        return None;
    }
    let ratio = match denominator {
        CpuDenominator::OneCore => (raw_percent_sum / 100.0).min(cores as f64),
        CpuDenominator::TotalCapacity => (raw_percent_sum / (100.0 * cores as f64)).clamp(0.0, 1.0),
    };
    Some(NormalizedCpu {
        ratio_01: ratio,
        denominator,
        core_count_used: cores,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Attribution {
    Process {
        pid: u32,
    },
    Application {
        application_id: String,
    },
    Coalition {
        coalition_id: String,
    },
    /// Ranking consumer not in the application inventory — never fuzzy-matched.
    Uncovered {
        consumer_name: String,
    },
}

pub fn attribute_ranking_consumer(
    consumer_name: &str,
    inventory_app_ids: &[&str],
    exact_app_id: Option<&str>,
) -> Attribution {
    if let Some(id) = exact_app_id {
        if inventory_app_ids.iter().any(|a| *a == id) {
            return Attribution::Application {
                application_id: id.to_string(),
            };
        }
    }
    // Intentionally no similarity / substring matching.
    Attribution::Uncovered {
        consumer_name: consumer_name.to_string(),
    }
}

/// Energy reading must declare origin; zero samples => not evaluable (no fabricated zero savings).
#[derive(Debug, Clone, PartialEq)]
pub enum EnergySample {
    Measured {
        watts: f64,
        origin: String,
        method: String,
    },
    NotEvaluable {
        reason: String,
    },
}

pub fn energy_from_samples(samples_w: &[f64], origin: &str, method: &str) -> EnergySample {
    if samples_w.is_empty() {
        return EnergySample::NotEvaluable {
            reason: "zero samples".into(),
        };
    }
    if samples_w.iter().any(|v| !v.is_finite()) {
        return EnergySample::NotEvaluable {
            reason: "non-finite sample".into(),
        };
    }
    let mean = samples_w.iter().sum::<f64>() / samples_w.len() as f64;
    EnergySample::Measured {
        watts: mean,
        origin: origin.to_string(),
        method: method.to_string(),
    }
}

/// Helper for MetricValue construction in tests/fixtures.
pub fn metric(
    id: &str,
    value: Option<f64>,
    state: MetricState,
    ts: u64,
    unit: MetricUnit,
) -> MetricValue {
    use crate::engine::recovery_contracts::MetricDirection;
    MetricValue {
        metric_id: id.into(),
        value,
        unit,
        direction: MetricDirection::Neutral,
        state,
        source: "fixture".into(),
        monotonic_ts_ns: ts,
        uncertainty: None,
    }
}

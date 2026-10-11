//! C06 — capabilities / feasibility.

use apollo_engine::engine::recovery_capabilities::{
    discover_capabilities, feasible, is_critical_role, ProcessRole, Support,
};
use apollo_engine::engine::recovery_contracts::{MetricState, MetricUnit};
use apollo_engine::engine::recovery_telemetry::{metric, FreshnessProfile, RecoverySnapshot};

#[test]
fn unknown_capability_not_viable() {
    let cat = discover_capabilities("26.0", true);
    assert_eq!(cat.caps["mystery_actuator"].support, Support::Unknown);
    let snap = RecoverySnapshot {
        snapshot_id: "s".into(),
        boot_id: "b".into(),
        sequence: 1,
        monotonic_ns: 100,
        utc: "t".into(),
        context_epoch: 1,
        metrics: vec![metric(
            "audio_active",
            Some(0.0),
            MetricState::Valid,
            90,
            MetricUnit::Ratio01,
        )],
    };
    let ctx = feasible(
        &snap,
        &cat,
        "m4-16g-balanced-v1",
        "audio_active",
        &FreshnessProfile { max_age_ns: 50 },
        &[],
    );
    assert!(ctx
        .excluded
        .iter()
        .any(|e| e.action_kind == "mystery_actuator"));
    assert!(!ctx.viable.iter().any(|v| v == "mystery_actuator"));
}

#[test]
fn permission_absent_excludes_boost() {
    let cat = discover_capabilities("26.0", false);
    assert_eq!(cat.caps["boost"].support, Support::Unsupported);
}

#[test]
fn critical_windowserver_not_freezable_by_role() {
    let role = ProcessRole {
        boot_id: "b".into(),
        pid: 88,
        role: "windowserver",
    };
    assert!(is_critical_role(&role));
    let cat = discover_capabilities("26.0", true);
    let snap = RecoverySnapshot {
        snapshot_id: "s".into(),
        boot_id: "b".into(),
        sequence: 1,
        monotonic_ns: 100,
        utc: "t".into(),
        context_epoch: 1,
        metrics: vec![],
    };
    let ctx = feasible(
        &snap,
        &cat,
        "p",
        "audio_active",
        &FreshnessProfile { max_age_ns: 50 },
        &[role],
    );
    assert!(ctx
        .excluded
        .iter()
        .any(|e| e.action_kind.contains("windowserver") || e.reason.contains("critical")));
}

#[test]
fn stale_media_excludes_speculative_actuators() {
    let cat = discover_capabilities("26.0", true);
    let snap = RecoverySnapshot {
        snapshot_id: "s".into(),
        boot_id: "b".into(),
        sequence: 1,
        monotonic_ns: 10_000,
        utc: "t".into(),
        context_epoch: 1,
        metrics: vec![metric(
            "audio_active",
            Some(1.0),
            MetricState::Valid,
            1,
            MetricUnit::Ratio01,
        )],
    };
    let ctx = feasible(
        &snap,
        &cat,
        "p",
        "audio_active",
        &FreshnessProfile { max_age_ns: 10 },
        &[],
    );
    assert!(ctx.excluded.iter().any(|e| e.action_kind == "boost"));
}

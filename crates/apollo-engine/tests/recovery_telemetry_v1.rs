//! C03 — signal validity and process identity (fixtures only).

use apollo_engine::engine::recovery_contracts::{MetricState, MetricUnit};
use apollo_engine::engine::recovery_telemetry::{
    Attribution, CpuDenominator, EnergySample, FreshnessProfile, RecoverySnapshot,
    ScopedProcessIdentity, SignalFreshness, SnapshotReject, attribute_ranking_consumer,
    energy_from_samples, freshness, metric, normalize_cpu, same_process,
    validate_snapshot_for_action,
};

#[test]
fn recycled_pid_is_not_same_process() {
    let live = ScopedProcessIdentity {
        boot_id: "boot-a".into(),
        pid: 4242,
        start_sec: 1000,
        start_usec: 0,
        executable: "FixtureApp".into(),
        application_id: Some("com.fixture.app".into()),
    };
    let recycled = ScopedProcessIdentity {
        start_sec: 5000,
        start_usec: 1,
        ..live.clone()
    };
    assert!(same_process(&live, &live));
    assert!(!same_process(&live, &recycled));
}

#[test]
fn boot_id_change_rejects_cross_reboot_identity() {
    let before = ScopedProcessIdentity {
        boot_id: "boot-1".into(),
        pid: 10,
        start_sec: 1,
        start_usec: 0,
        executable: "x".into(),
        application_id: None,
    };
    let after = ScopedProcessIdentity {
        boot_id: "boot-2".into(),
        ..before.clone()
    };
    assert!(!same_process(&before, &after));
}

#[test]
fn utc_jump_or_future_stamp_is_not_valid_freshness() {
    let m = metric(
        "die_temp_c",
        Some(45.0),
        MetricState::Valid,
        10_000,
        MetricUnit::Celsius,
    );
    let profile = FreshnessProfile {
        max_age_ns: 5_000,
    };
    // now behind stamp → error (clock jump / bad stamp)
    assert_eq!(freshness(&m, 1_000, &profile), SignalFreshness::Error);
    // aged beyond profile → stale
    assert_eq!(freshness(&m, 20_000, &profile), SignalFreshness::Stale);
}

#[test]
fn absent_thermal_is_unsupported_not_zero() {
    let m = metric(
        "die_temp_c",
        None,
        MetricState::Unsupported,
        0,
        MetricUnit::Celsius,
    );
    assert!(m.as_display_number().is_none());
    assert_eq!(
        freshness(
            &m,
            1,
            &FreshnessProfile {
                max_age_ns: 1_000
            }
        ),
        SignalFreshness::Unsupported
    );
}

#[test]
fn stale_audio_blocks_action_despite_fresh_snapshot_clock() {
    let snap = RecoverySnapshot {
        snapshot_id: "s1".into(),
        boot_id: "boot-a".into(),
        sequence: 9,
        monotonic_ns: 100_000,
        utc: "2026-10-01T00:00:00Z".into(),
        context_epoch: 3,
        metrics: vec![
            metric(
                "memory_pressure",
                Some(0.4),
                MetricState::Valid,
                99_000,
                MetricUnit::Ratio01,
            ),
            metric(
                "audio_active",
                Some(1.0),
                MetricState::Valid,
                1_000, // captured long ago relative to snapshot
                MetricUnit::Ratio01,
            ),
        ],
    };
    let profiles = vec![(
        "audio_active".into(),
        FreshnessProfile {
            max_age_ns: 10_000,
        },
    )];
    let err = validate_snapshot_for_action(
        &snap,
        &["audio_active"],
        &profiles,
        "boot-a",
    )
    .expect_err("stale required audio must reject");
    match err {
        SnapshotReject::RequiredSignalNotValid { metric_id, state } => {
            assert_eq!(metric_id, "audio_active");
            assert_eq!(state, SignalFreshness::Stale);
        }
        other => panic!("unexpected {other:?}"),
    }
}

#[test]
fn cpu_normalization_declares_denominator() {
    let one = normalize_cpu(50.0, 10, CpuDenominator::OneCore).unwrap();
    assert_eq!(one.denominator, CpuDenominator::OneCore);
    assert!((one.ratio_01 - 0.5).abs() < 1e-9);

    let total = normalize_cpu(50.0, 10, CpuDenominator::TotalCapacity).unwrap();
    assert_eq!(total.denominator, CpuDenominator::TotalCapacity);
    assert!((total.ratio_01 - 0.05).abs() < 1e-9);
}

#[test]
fn ranking_consumer_absent_from_inventory_is_uncovered_not_fuzzy() {
    let attr = attribute_ranking_consumer(
        "Brave Helper (Renderer)",
        &["com.apple.Safari", "com.google.Chrome"],
        None,
    );
    assert_eq!(
        attr,
        Attribution::Uncovered {
            consumer_name: "Brave Helper (Renderer)".into()
        }
    );
}

#[test]
fn zero_energy_samples_are_not_evaluable() {
    assert!(matches!(
        energy_from_samples(&[], "smc", "mean"),
        EnergySample::NotEvaluable { .. }
    ));
}

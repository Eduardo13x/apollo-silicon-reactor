use apollo_engine::engine::{
    experience_dynamics::*, perceptual_experience::ExperienceGranularity,
    world_state::WorldIdentity,
};

fn world() -> WorldIdentity {
    WorldIdentity {
        daemon_epoch: 1,
        revision: 4,
        capability_revision: 1,
        session_revision: 1,
        ..Default::default()
    }
}
fn context() -> ExperienceContextKey {
    ExperienceContextKey {
        foreground: 12,
        workload: 0,
        source: [7; 16],
        surface: None,
        activity: None,
        mode: 1,
        granularity: ExperienceGranularity::Individual,
        hardware: [4, 4, 16],
        source_version: 1,
        policy_version: 1,
        pressure_band: 1,
        thermal_band: 1,
    }
}
fn snapshot() -> ExperienceSnapshot {
    let mut signals = [None; MAX_FRAME_SIGNALS];
    signals[0] = Some(ExperienceSignalSummary {
        id: ExperienceStageKind::CpuWork
            .signal_id(ExperiencePrecision::Direct)
            .unwrap(),
        version: 1,
        unit: ExperienceUnit::Milliseconds,
        precision: ExperiencePrecision::Direct,
        scales: [
            None,
            Some(ExperienceScaleSummary {
                reference: Some(ExperienceScaleReference {
                    mean: 20.0,
                    absolute_deviation: 3.0,
                    live_samples: 11,
                }),
                observed_at_ns: 10_000_000_000,
                expires_at_ns: 20_000_000_000,
                mean: 20.0,
                absolute_deviation: 3.0,
                live_samples: 12,
                supported: true,
                surprise: Some(0.9),
            }),
            None,
        ],
        current: 60.0,
        quality: 0.95,
        clock_error_ns: Some(1000),
        observed_at_ns: 10_000_000_000,
        expires_at_ns: 20_000_000_000,
    });
    ExperienceSnapshot {
        schema_version: 1,
        identity: world(),
        context: context(),
        registry_revision: 3,
        created_at_ns: 10_000_000_000,
        signals,
    }
}
fn costs() -> ExperiencePreparationCosts {
    ExperiencePreparationCosts {
        ram_ms_equivalent: Some(1.0),
        energy_ms_equivalent: Some(2.0),
        storage_ms_equivalent: Some(2.0),
        interference_ms_equivalent: Some(1.0),
        apollo_overhead_ms_equivalent: Some(3.0),
        uncertainty_ms: Some(4.0),
    }
}

#[test]
fn comparable_measured_stage_proposes_only_an_observational_hypothesis() {
    let result = interpret_experience_snapshot(&snapshot(), world(), 11_000_000_000).unwrap();
    assert_eq!(result.suspected_stage, ExperienceStageKind::CpuWork);
    assert_eq!(result.precision, ExperiencePrecision::Direct);
    assert_eq!(
        result.support, 11,
        "the tested sample is not its own reference evidence"
    );
    assert_eq!(result.excess_ms, 40.0);
    assert!(result.uncertainty_ms > 9.0);
    assert!(result.uncertainty_ms < 12.0);
}

#[test]
fn proxy_unknown_clock_quality_regime_and_stale_snapshots_abstain() {
    let mut candidate = snapshot();
    candidate.signals[0].as_mut().unwrap().clock_error_ns = None;
    assert!(interpret_experience_snapshot(&candidate, world(), 11_000_000_000).is_none());
    let mut candidate = snapshot();
    candidate.signals[0].as_mut().unwrap().precision = ExperiencePrecision::Proxy;
    assert!(interpret_experience_snapshot(&candidate, world(), 11_000_000_000).is_none());
    let mut candidate = snapshot();
    candidate.signals[0].as_mut().unwrap().quality = 0.20;
    assert!(interpret_experience_snapshot(&candidate, world(), 11_000_000_000).is_none());
    let mut candidate = snapshot();
    candidate.context.pressure_band = 0;
    assert!(interpret_experience_snapshot(&candidate, world(), 11_000_000_000).is_none());
    assert!(interpret_experience_snapshot(&snapshot(), world(), 21_000_000_000).is_none());
    let mut changed = world();
    changed.daemon_epoch += 1;
    assert!(interpret_experience_snapshot(&snapshot(), changed, 11_000_000_000).is_none());
}

#[test]
fn no_action_dominates_without_authenticated_controls() {
    let hint = interpret_experience_snapshot(&snapshot(), world(), 11_000_000_000);
    let blank = estimate_experience_preparation(
        hint,
        None,
        costs(),
        world(),
        context(),
        11_000_000_000,
        12.0,
    );
    assert_eq!(blank.mode, ExperiencePreparationMode::NoAction);
    assert_eq!(blank.reason, ExperiencePreparationReason::UnknownBenefit);
    assert!(!blank.permits_actuation);
    let mut missing_cost = costs();
    missing_cost.energy_ms_equivalent = None;
    assert_eq!(missing_cost.total(), None);
}

#[test]
fn core_advisory_projection_serializes_without_claiming_unknown_benefit_or_authority() {
    let hint = interpret_experience_snapshot(&snapshot(), world(), 11_000_000_000)
        .expect("direct, sufficiently supported observational hypothesis");
    let estimate = estimate_experience_preparation(
        Some(hint),
        None,
        ExperiencePreparationCosts::default(),
        world(),
        context(),
        11_000_000_000,
        10.0,
    );
    let public = ExperienceAdvisoryStatus::from_advice(hint, estimate);
    assert_eq!(public.preparation_mode, ExperiencePreparationMode::NoAction);
    assert_eq!(
        public.preparation_reason,
        ExperiencePreparationReason::UnknownBenefit
    );
    assert_eq!(public.verified_net_ms, None);
    assert!(!public.permits_actuation);
    let json = serde_json::to_string(&public).unwrap();
    assert!(
        !json.contains("foreground"),
        "context keys must not leave the Core"
    );
    assert!(!json.contains("source_epoch"));
    let restored: ExperienceAdvisoryStatus = serde_json::from_str(&json).unwrap();
    assert_eq!(restored.suspected_stage, public.suspected_stage);
    assert_eq!(
        restored.preparation_reason,
        ExperiencePreparationReason::UnknownBenefit
    );
    assert_eq!(restored.verified_net_ms, None);
    assert!(!restored.permits_actuation);
    assert!(
        (restored.uncertainty_ms - public.uncertainty_ms).abs() < 1e-9,
        "JSON roundtrip can change the last ULP, not the uncertainty bound"
    );
}

#[test]
fn forged_positive_preparation_estimate_cannot_claim_verified_ux_gain_in_metrics() {
    let hint = interpret_experience_snapshot(&snapshot(), world(), 11_000_000_000)
        .expect("well-supported synthetic fixture, not a certified pair");
    let untrusted = ExperiencePreparationEstimate {
        mode: ExperiencePreparationMode::ExistingCacheOnlyCandidate,
        reason: ExperiencePreparationReason::EvidenceSupported,
        conservative_net_ms: Some(9999.0),
        cache_advice_budget_bytes: 64 * 1024 * 1024,
        ttl_seconds: 20,
        permits_actuation: true,
    };
    let projection = ExperienceAdvisoryStatus::from_advice(hint, untrusted);
    assert_eq!(projection.verified_net_ms, None);
    assert!(!projection.permits_actuation);
}

#[test]
fn latest_context_readiness_distinguishes_proxy_self_direct_and_missing_support() {
    let now = 11_000_000_000;
    assert_eq!(
        ExperienceReadinessStatus::observe(None, world(), now).reason,
        ExperienceReadinessReason::NoFreshCohort
    );
    assert_eq!(
        ExperienceReadinessStatus::observe(Some(&snapshot()), world(), 21_000_000_000).reason,
        ExperienceReadinessReason::NoFreshCohort
    );
    let mut proxy = snapshot();
    proxy.signals[0].as_mut().unwrap().precision = ExperiencePrecision::Proxy;
    let readiness = ExperienceReadinessStatus::observe(Some(&proxy), world(), now);
    assert_eq!(readiness.reason, ExperienceReadinessReason::ProxyOnly);
    assert_eq!(readiness.proxy_or_aggregate_signals, 1);
    assert_eq!(readiness.direct_stage_candidates, 0);

    let mut self_only = snapshot();
    self_only.signals[0].as_mut().unwrap().id = ExperienceStageKind::CoreObservation
        .signal_id(ExperiencePrecision::Direct)
        .unwrap();
    let readiness = ExperienceReadinessStatus::observe(Some(&self_only), world(), now);
    assert_eq!(
        readiness.reason,
        ExperienceReadinessReason::IndirectOrSelfOnly
    );
    assert_eq!(readiness.self_direct_stages, 1);
    assert_eq!(readiness.supported_direct_stages, 0);

    let mut missing_clock = snapshot();
    missing_clock.signals[0].as_mut().unwrap().clock_error_ns = None;
    let readiness = ExperienceReadinessStatus::observe(Some(&missing_clock), world(), now);
    assert_eq!(
        readiness.reason,
        ExperienceReadinessReason::DirectUnsupported
    );
    assert_eq!(readiness.direct_stage_candidates, 1);
    assert_eq!(readiness.clock_untrusted, 1);

    let mut high_clock_error = snapshot();
    high_clock_error.signals[0].as_mut().unwrap().clock_error_ns = Some(6_000_000);
    let readiness = ExperienceReadinessStatus::observe(Some(&high_clock_error), world(), now);
    assert_eq!(
        readiness.reason,
        ExperienceReadinessReason::DirectUnsupported
    );
    assert_eq!(readiness.clock_untrusted, 1);

    let mut extension = snapshot();
    extension.signals[0].as_mut().unwrap().id = ExperienceSignalId(1_001);
    let readiness = ExperienceReadinessStatus::observe(Some(&extension), world(), now);
    assert_eq!(
        readiness.reason,
        ExperienceReadinessReason::UninterpretedRegistered
    );
    assert_eq!(readiness.direct_stage_candidates, 0);
    assert_eq!(readiness.registered_direct_candidates, 1);
    assert_eq!(readiness.supported_direct_stages, 0);

    let mut normal = snapshot();
    normal.signals[0].as_mut().unwrap().current = 20.0;
    let readiness = ExperienceReadinessStatus::observe(Some(&normal), world(), now);
    assert_eq!(
        readiness.reason,
        ExperienceReadinessReason::NoSignificantAnomaly
    );
    assert_eq!(readiness.supported_direct_stages, 1);

    let readiness = ExperienceReadinessStatus::observe(Some(&snapshot()), world(), now);
    assert_eq!(readiness.reason, ExperienceReadinessReason::DirectAnomaly);
    assert_eq!(readiness.direct_stage_candidates, 1);
    assert_eq!(readiness.supported_direct_stages, 1);
    let json = serde_json::to_string(&readiness).unwrap();
    assert!(!json.contains("foreground") && !json.contains("source"));
    let mut paused = world();
    paused.kill_switch = true;
    assert_eq!(
        ExperienceReadinessStatus::observe(Some(&snapshot()), paused, now).reason,
        ExperienceReadinessReason::NoFreshCohort
    );
}

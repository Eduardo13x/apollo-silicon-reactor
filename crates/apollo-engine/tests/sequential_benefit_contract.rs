use apollo_engine::engine::sequential_benefit::{
    BenefitObservation, BenefitVerdict, SequentialBenefitVerifier, MAX_BENEFIT_GROUPS,
};

fn sample(sequence: u64, effect: i64) -> BenefitObservation {
    BenefitObservation {
        boot_epoch: 7,
        sequence,
        action_key: "markov_prewarm:predicted_app".into(),
        stratum_hash: 1,
        policy_version: 1,
        horizon_cycles: 120,
        deadline_cycles: 500,
        treatment_start: 10,
        treatment_end: 130,
        control_start: 131,
        control_end: 251,
        treatment_utility_micros: effect,
        control_utility_micros: 0,
    }
}

#[test]
fn sequential_benefit_requires_more_than_a_few_favorable_pairs() {
    let mut verifier = SequentialBenefitVerifier::new(7);
    assert!(verifier.snapshot().latest.is_none());
    verifier.record(sample(1, 500_000));
    let status = verifier.snapshot();
    let estimate = status.latest.unwrap();
    assert_eq!(estimate.samples, 1);
    assert_eq!(estimate.verdict, BenefitVerdict::Insufficient);
    assert!(!status.user_benefit_verified);
    for n in 2..=5_000 {
        verifier.record(sample(n, 500_000));
    }
    let estimate = verifier.snapshot().latest.unwrap();
    assert_eq!(estimate.samples, 5_000);
    assert_eq!(estimate.verdict, BenefitVerdict::BenefitSupported);
    assert!(estimate.lower > 0.02);
    assert_eq!(estimate.mean, 0.5);
    let radius = 4.0_f64 * ((2.0_f64 * 5_000.0 * 5_001.0 * 64.0 / 0.05).ln() / 10_000.0).sqrt();
    assert!((estimate.lower - (0.5 - radius)).abs() < 1e-12);
    assert!((estimate.upper - (0.5 + radius)).abs() < 1e-12);
    assert_eq!(
        verifier.snapshot(),
        verifier.snapshot(),
        "inspection is not evidence"
    );
}

#[test]
fn sequential_benefit_separates_harm_neutral_and_small_effects() {
    for (effect, expected) in [
        (-500_000, BenefitVerdict::HarmSupported),
        (0, BenefitVerdict::Inconclusive),
        (1_000, BenefitVerdict::Inconclusive),
    ] {
        let mut verifier = SequentialBenefitVerifier::new(7);
        for n in 1..=5_000 {
            verifier.record(sample(n, effect));
        }
        assert_eq!(verifier.snapshot().latest.unwrap().verdict, expected);
    }
}

#[test]
fn sequential_benefit_deduplicates_out_of_order_and_ancient_replays() {
    let mut verifier = SequentialBenefitVerifier::new(7);
    verifier.record(sample(2, 0));
    verifier.record(sample(1, 0));
    verifier.record(sample(2, 0));
    assert_eq!(verifier.snapshot().accepted_pairs, 2);
    for n in 3..=600 {
        verifier.record(sample(n, 0));
    }
    verifier.record(sample(1, 999_999));
    assert_eq!(verifier.snapshot().accepted_pairs, 600);
    assert_eq!(verifier.snapshot().replayed_pairs, 2);
}

#[test]
fn sequential_benefit_scopes_action_context_and_policy_without_recycling_alpha() {
    let mut verifier = SequentialBenefitVerifier::new(7);
    for n in 1..=MAX_BENEFIT_GROUPS as u64 {
        let mut observation = sample(n, 0);
        observation.stratum_hash = n;
        verifier.record(observation);
    }
    assert_eq!(verifier.snapshot().groups, MAX_BENEFIT_GROUPS as u64);
    let mut extra = sample(65, 1);
    extra.policy_version = 2;
    verifier.record(extra);
    assert_eq!(verifier.snapshot().blocker, "group-capacity");
    assert_eq!(verifier.snapshot().groups, MAX_BENEFIT_GROUPS as u64);
}

#[test]
fn sequential_benefit_rejects_overlaps_late_windows_units_and_foreign_boots() {
    let mut bad = Vec::new();
    let mut item = sample(1, 0);
    item.boot_epoch = 8;
    bad.push(item);
    let mut item = sample(1, 0);
    item.control_start = 100;
    item.control_end = 220;
    bad.push(item);
    let mut item = sample(1, 0);
    item.control_end += 1;
    bad.push(item);
    bad.push(sample(1, 1_000_001));
    let mut item = sample(1, 0);
    item.action_key = "boost:WindowServer".into();
    bad.push(item);
    for item in bad {
        let mut verifier = SequentialBenefitVerifier::new(7);
        verifier.record(item);
        assert_eq!(verifier.snapshot().accepted_pairs, 0);
        assert!(!verifier.snapshot().blocker.is_empty());
    }
}

#[test]
fn sequential_benefit_attrition_revokes_support_without_erasing_samples() {
    let mut verifier = SequentialBenefitVerifier::new(7);
    for n in 1..=5_000 {
        verifier.record(sample(n, 500_000));
    }
    verifier.invalidate("censored-experiment");
    let status = verifier.snapshot();
    assert_eq!(
        status.latest.unwrap().verdict,
        BenefitVerdict::ProtocolInvalid
    );
    assert_eq!(status.benefit_supported_groups, 0);
    assert_eq!(status.accepted_pairs, 5_000);
}

#[test]
fn sequential_benefit_does_not_pool_different_policies_or_contexts() {
    let mut verifier = SequentialBenefitVerifier::new(7);
    verifier.record(sample(1, 0));
    let mut second = sample(2, 0);
    second.policy_version = 2;
    verifier.record(second);
    let mut third = sample(3, 0);
    third.stratum_hash = 2;
    verifier.record(third);
    let status = verifier.snapshot();
    assert_eq!(status.groups, 3);
    assert_eq!(status.latest.unwrap().samples, 1);
}

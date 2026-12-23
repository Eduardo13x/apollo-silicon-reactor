//! Deterministic, INERT synthetic metapolicy tasks. These demonstrate
//! selection/holdout isolation, not a new deployed learner or causal gain.

use apollo_engine::engine::machine_understanding::*;

fn synthetic_task(id: u64, family: WorkloadClass, part: MetaTaskPartition) -> MetaTaskFixture {
    let (source_family, source, descriptor) = match id % 3 {
        0 => (
            MetaSourceFamily::HostResourceDynamics,
            SourceId(6),
            DESC_PRESSURE,
        ),
        1 => (
            MetaSourceFamily::ProcessResourceDynamics,
            SourceId(1),
            DESC_PROCESS_CPU,
        ),
        _ => (
            MetaSourceFamily::NetworkTrafficDynamics,
            SourceId(8),
            DESC_NETWORK_BYTES_PER_SEC,
        ),
    };
    MetaTaskFixture {
        task_id: id,
        source,
        source_generation: 1,
        entity: EntityId(100 + id),
        descriptor,
        source_family,
        family,
        partition: part,
        training_episode: id * 2 - 1,
        holdout_episode: id * 2,
        training_ended_ns: id * 100_000_000_000,
        holdout_began_ns: id * 100_000_000_000 + 1_000_000_000,
        holdout_ended_ns: id * 100_000_000_000 + 61_000_000_000,
        independent_buckets: 12,
        exploratory_baseline_mae: 1.0,
        exploratory_trend_mae: 0.85,
        exploratory_two_point_mae: 0.95,
        exploratory_trend_lower_95: if id == 1 || id == 2 || id == 5 || id == 6 {
            -0.04
        } else {
            0.08
        },
        exploratory_two_point_lower_95: -0.06,
        heldout_baseline_mae: 1.0,
        heldout_trend_mae: match id {
            1 | 5 => 1.25,
            2 | 6 => 1.2,
            7 => 0.7,
            8 => 0.75,
            _ => 0.8,
        },
        heldout_two_point_mae: 0.92,
    }
}

fn eight_independent_tasks() -> Vec<MetaTaskFixture> {
    [
        (WorkloadClass::Compiling, MetaTaskPartition::Training),
        (WorkloadClass::Browsing, MetaTaskPartition::Training),
        (WorkloadClass::Media, MetaTaskPartition::Training),
        (WorkloadClass::Compiling, MetaTaskPartition::Training),
        (WorkloadClass::Media, MetaTaskPartition::Heldout),
        (WorkloadClass::Browsing, MetaTaskPartition::Heldout),
        (WorkloadClass::Compiling, MetaTaskPartition::Heldout),
        (WorkloadClass::Media, MetaTaskPartition::Heldout),
    ]
    .into_iter()
    .enumerate()
    .map(|(i, (family, part))| synthetic_task(i as u64 + 1, family, part))
    .collect()
}

#[test]
fn r13_independent_eight_tasks_three_families_four_heldout_equal_budget_and_negative_results() {
    let input = eight_independent_tasks();
    let report = evaluate_synthetic_meta_policies(&input, 8).unwrap();
    assert_eq!(report.training_tasks, 4);
    assert_eq!(report.heldout_tasks, 4);
    assert_eq!(report.heldout_families, 3);
    assert_eq!(report.equal_budget_per_policy, 8);
    assert_eq!(
        report.proposed_policy_from_training,
        Some(MethodSelectionPolicy::ConservativePositiveBound)
    );
    assert_eq!(report.training_policies[0].worse_or_equal_to_persistence, 2);
    assert_eq!(report.training_policies[1].worse_or_equal_to_persistence, 0);
    assert_eq!(
        report.training_policies[0].charged_budget_units,
        report.training_policies[1].charged_budget_units
    );
    assert!(report.synthetic_fixture_only && report.more_field_evidence_required);
    let greedy = &report.policies[0];
    let conservative = &report.policies[1];
    assert_eq!(greedy.policy, MethodSelectionPolicy::LowestExploratoryMae);
    assert_eq!(
        conservative.policy,
        MethodSelectionPolicy::ConservativePositiveBound
    );
    assert_eq!(
        greedy.charged_budget_units,
        conservative.charged_budget_units
    );
    assert_eq!(greedy.charged_budget_units, 8);
    assert_eq!(greedy.attempts, 4);
    assert_eq!(conservative.attempts, 2);
    assert_eq!(conservative.abstentions, 2);
    assert_eq!(greedy.worse_or_equal_to_persistence, 2);
    assert_eq!(conservative.worse_or_equal_to_persistence, 0);
    assert_eq!(greedy.better_than_persistence, 2);
    assert_eq!(conservative.better_than_persistence, 2);
    assert!(greedy.heldout_model_error > conservative.heldout_model_error);
    for policy in &report.policies {
        assert!(!policy.causal_verified && !policy.promoted_to_core);
        assert_eq!(policy.evidence_kind, "synthetic-independent-task-fixture");
    }
}

#[test]
fn r13_no_same_episode_future_labels_duplicate_tasks_or_budget_advantage() {
    let good = eight_independent_tasks();
    assert_eq!(
        evaluate_synthetic_meta_policies(&good, 4),
        Err(MetaEvaluationError::UnequalBudget)
    );
    let mut same_episode = good.clone();
    same_episode[7].holdout_episode = same_episode[7].training_episode;
    assert_eq!(
        evaluate_synthetic_meta_policies(&same_episode, 8),
        Err(MetaEvaluationError::InvalidTask)
    );
    let mut future_leak = good.clone();
    future_leak[6].holdout_began_ns = future_leak[6].training_ended_ns;
    assert_eq!(
        evaluate_synthetic_meta_policies(&future_leak, 8),
        Err(MetaEvaluationError::InvalidTask)
    );
    let mut cross_partition_future = good.clone();
    for task in cross_partition_future.iter_mut().take(4) {
        task.training_ended_ns += 600_000_000_000;
        task.holdout_began_ns += 600_000_000_000;
        task.holdout_ended_ns += 600_000_000_000;
    }
    assert_eq!(
        evaluate_synthetic_meta_policies(&cross_partition_future, 8),
        Err(MetaEvaluationError::DuplicateOrLeakingEpisode),
        "a future training-task outcome cannot select a policy for prior meta-heldout tasks"
    );
    let mut impossible_buckets = good.clone();
    impossible_buckets[0].holdout_ended_ns = impossible_buckets[0].holdout_began_ns + 1;
    assert_eq!(
        evaluate_synthetic_meta_policies(&impossible_buckets, 8),
        Err(MetaEvaluationError::InvalidTask)
    );
    let mut over_budget_buckets = good.clone();
    over_budget_buckets[0].independent_buckets = 65;
    over_budget_buckets[0].holdout_ended_ns =
        over_budget_buckets[0].holdout_began_ns + 320_000_000_000;
    assert_eq!(
        evaluate_synthetic_meta_policies(&over_budget_buckets, 8),
        Err(MetaEvaluationError::InvalidTask)
    );
    let mut over_deadline = good.clone();
    over_deadline[0].holdout_ended_ns = over_deadline[0].holdout_began_ns + 901_000_000_000;
    assert_eq!(
        evaluate_synthetic_meta_policies(&over_deadline, 8),
        Err(MetaEvaluationError::InvalidTask)
    );
    let mut cross_source_same_episode = good.clone();
    cross_source_same_episode[7].training_episode = cross_source_same_episode[0].training_episode;
    assert_eq!(
        evaluate_synthetic_meta_policies(&cross_source_same_episode, 8),
        Err(MetaEvaluationError::DuplicateOrLeakingEpisode)
    );
    let mut repeated_task = good.clone();
    repeated_task[7].task_id = repeated_task[6].task_id;
    assert_eq!(
        evaluate_synthetic_meta_policies(&repeated_task, 8),
        Err(MetaEvaluationError::DuplicateOrLeakingEpisode)
    );
    let mut recycled_source_episode = good.clone();
    recycled_source_episode[7].source = recycled_source_episode[4].source;
    recycled_source_episode[7].training_episode = recycled_source_episode[4].training_episode;
    assert_eq!(
        evaluate_synthetic_meta_policies(&recycled_source_episode, 8),
        Err(MetaEvaluationError::DuplicateOrLeakingEpisode)
    );
    let mut missing_family = good.clone();
    for task in &mut missing_family {
        task.source_family = MetaSourceFamily::HostResourceDynamics;
        task.source = SourceId(6);
        task.descriptor = DESC_PRESSURE;
    }
    assert_eq!(
        evaluate_synthetic_meta_policies(&missing_family, 8),
        Err(MetaEvaluationError::InsufficientFamilies)
    );
    let mut sparse_evidence = good;
    sparse_evidence[7].independent_buckets = 11;
    assert_eq!(
        evaluate_synthetic_meta_policies(&sparse_evidence, 8),
        Err(MetaEvaluationError::InvalidTask)
    );
}

#[test]
fn r13_independent_source_families_and_supported_fallback_method_not_oracle_selection() {
    let input = eight_independent_tasks();
    let mut duplicate_series = input.clone();
    duplicate_series[7].source = duplicate_series[4].source;
    duplicate_series[7].entity = duplicate_series[4].entity;
    duplicate_series[7].descriptor = duplicate_series[4].descriptor;
    // Different episode IDs cannot disguise the same full technical series
    // as a completely independent learning-method task.
    assert_eq!(
        evaluate_synthetic_meta_policies(&duplicate_series, 8),
        Err(MetaEvaluationError::DuplicateOrLeakingEpisode)
    );

    let mut mislabelled = input.clone();
    for task in &mut mislabelled {
        task.source = SourceId(6);
        task.descriptor = DESC_PRESSURE;
    }
    assert_eq!(
        evaluate_synthetic_meta_policies(&mislabelled, 8),
        Err(MetaEvaluationError::InvalidTask)
    );

    let mut other_supported = input.clone();
    other_supported[4].exploratory_trend_mae = 0.8;
    other_supported[4].exploratory_trend_lower_95 = -0.01;
    other_supported[4].exploratory_two_point_mae = 0.85;
    other_supported[4].exploratory_two_point_lower_95 = 0.06;
    other_supported[4].heldout_two_point_mae = 0.7;
    let result = evaluate_synthetic_meta_policies(&other_supported, 8).unwrap();
    assert_eq!(result.policies[1].attempts, 3);
    assert_eq!(result.policies[1].abstentions, 1);
    assert_eq!(
        result.proposed_policy_from_training,
        Some(MethodSelectionPolicy::ConservativePositiveBound)
    );

    let mut overflow = input;
    for task in &mut overflow {
        task.exploratory_baseline_mae = 1e308;
        task.exploratory_trend_mae = 1e308;
        task.exploratory_two_point_mae = 1e308;
        task.heldout_baseline_mae = 1e308;
        task.heldout_trend_mae = 1e308;
        task.heldout_two_point_mae = 1e308;
    }
    assert_eq!(
        evaluate_synthetic_meta_policies(&overflow, 8),
        Err(MetaEvaluationError::InvalidTask)
    );
}

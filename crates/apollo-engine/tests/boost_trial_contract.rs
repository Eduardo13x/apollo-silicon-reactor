use apollo_engine::engine::boost_trial::{BoostScope, BoostTrial, TrialContext};
use apollo_engine::engine::decision_ledger::{
    ActuatorDecisionEvent, ActuatorDecisionOutcome, CycleDecisionEvents, DecisionLedger,
    ReversionReason,
};
use apollo_engine::engine::effect_ledger::{AppliedEffect, ReconcileDisposition, ReconcileReceipt};
use apollo_engine::engine::telemetry_medallion::LabUtilitySample;
use apollo_engine::engine::world_state::WorldIdentity;

fn sampled(
    epoch: u64,
) -> (
    BoostTrial,
    u64,
    apollo_engine::engine::boost_trial::BoostAssignment,
) {
    let mut trial = BoostTrial::new(epoch);
    trial.set_enabled(true);
    for cycle in 1..2000 {
        if let Some(assignment) = trial.offer(scope(), context(), cycle, 2, 3) {
            return (trial, cycle, assignment);
        }
    }
    panic!("seeded stream never sampled");
}

fn settle_arm(
    trial: &mut BoostTrial,
    ledger: &mut DecisionLedger,
    assignment: apollo_engine::engine::boost_trial::BoostAssignment,
    cycle: u64,
) {
    let outcome = if assignment.withhold {
        ActuatorDecisionOutcome::Blocked
    } else {
        ActuatorDecisionOutcome::Applied
    };
    let effect = AppliedEffect::Nice { pid: 123, prior: 0 };
    trial.dispatched(
        assignment.correlation,
        outcome,
        if assignment.withhold {
            vec![]
        } else {
            vec![effect]
        },
    );
    let mut events = CycleDecisionEvents::default();
    events.push(
        ActuatorDecisionEvent::local(
            "boost:WindowServer",
            "WindowServer:pid:123",
            cycle,
            outcome,
            "actuation-broker",
            "trial",
        )
        .with_correlation(assignment.correlation),
    );
    let episodes = ledger.ingest_cycle_events(&mut events);
    assert_eq!(episodes.len(), 1);
    trial.observe_decisions(&episodes);
    assert!(trial.observe_sample(LabUtilitySample {
        decision_id: assignment.correlation,
        utility_micros: if assignment.withhold { 2000 } else { -5000 },
        resolved_cycle: cycle + 3,
        confounded: false,
        quality: 1.0
    }));
    if !assignment.withhold {
        trial.maintain(cycle + 4, context(), true, 1);
        assert_eq!(trial.status().state, "waiting-undo");
        trial.observe_restore(&ReconcileReceipt {
            effect,
            disposition: ReconcileDisposition::Reverted,
            parent_decision_id: Some(episodes[0].id),
            reason: ReversionReason::Unknown,
        });
    }
    trial.maintain(cycle + 5, context(), true, 0);
}

#[test]
fn both_random_orders_close_only_with_real_receipts_measurements_and_undo() {
    let mut orders = [false; 2];
    for epoch in 1..20 {
        let (mut trial, cycle, first) = sampled(epoch);
        orders[usize::from(first.withhold)] = true;
        let mut ledger = DecisionLedger::new();
        settle_arm(&mut trial, &mut ledger, first, cycle);
        assert_eq!(trial.status().verification.accepted_pairs, 0);
        let second = trial.offer(scope(), context(), cycle + 6, 4, 5).unwrap();
        assert_ne!(first.withhold, second.withhold);
        settle_arm(&mut trial, &mut ledger, second, cycle + 6);
        let status = trial.status();
        assert_eq!(status.completed, 1);
        assert_eq!(status.verification.accepted_pairs, 1);
        assert!(
            (status.verification.latest.unwrap().mean + 0.007).abs() < 1e-10,
            "negative outcomes stay negative"
        );
        assert!(!status.verification.user_benefit_verified);
    }
    assert_eq!(orders, [true, true]);
}

#[test]
fn no_op_failed_or_dirty_control_never_reaches_estimator() {
    for outcome in [
        ActuatorDecisionOutcome::NoOp,
        ActuatorDecisionOutcome::Failed,
        ActuatorDecisionOutcome::Blocked,
    ] {
        let (mut trial, _, arm) = sampled(1);
        // Force a mismatching terminal regardless of randomized role.
        let actual = if arm.withhold {
            ActuatorDecisionOutcome::Applied
        } else {
            outcome
        };
        trial.dispatched(arm.correlation, actual, vec![]);
        assert!(!trial.is_open());
        assert_eq!(trial.status().censored, 1);
        assert_eq!(trial.status().verification.accepted_pairs, 0);
    }
}

#[test]
fn transient_effect_during_second_control_censors_even_if_gone_before_measurement() {
    let (mut trial, cycle, first) = (1..20).map(sampled).find(|(_, _, a)| !a.withhold).unwrap();
    settle_arm(&mut trial, &mut DecisionLedger::new(), first, cycle);
    let second = trial.offer(scope(), context(), cycle + 6, 4, 5).unwrap();
    assert!(second.withhold);
    trial.dispatched(
        second.correlation,
        ActuatorDecisionOutcome::Blocked,
        Vec::new(),
    );
    trial.maintain(cycle + 7, context(), true, 1);
    trial.maintain(cycle + 8, context(), true, 0);
    assert!(!trial.is_open());
    assert_eq!(trial.status().last_censor, "control-contaminated");
    assert_eq!(trial.status().verification.accepted_pairs, 0);
}

#[test]
fn unrelated_intervention_censors_without_hiding_it_or_minting_zero_utility() {
    let (mut trial, cycle, _) = sampled(4);
    let mut events = CycleDecisionEvents::default();
    events.push(ActuatorDecisionEvent::local(
        "boost:Other",
        "Other:pid:999",
        cycle,
        ActuatorDecisionOutcome::Applied,
        "actuation-broker",
        "normal action wins",
    ));
    trial.observe_decisions(&DecisionLedger::new().ingest_cycle_events(&mut events));
    assert!(!trial.is_open());
    assert_eq!(trial.status().blocker, "other-intervention");
    assert_eq!(trial.status().verification.accepted_pairs, 0);
}

#[test]
fn missing_or_late_measurements_and_capability_changes_censor() {
    let (mut trial, cycle, arm) = sampled(4);
    assert!(trial.observe_sample(LabUtilitySample {
        decision_id: arm.correlation,
        utility_micros: 0,
        resolved_cycle: cycle + 4,
        confounded: false,
        quality: 1.0
    }));
    assert!(!trial.is_open());
    let (mut trial, cycle, _) = sampled(4);
    let mut changed = context();
    changed.world.capability_revision += 1;
    trial.maintain(cycle + 1, changed, true, 0);
    assert!(!trial.is_open());
}

#[test]
fn sensitive_or_unavailable_experiment_gates_never_become_eligible() {
    use apollo_engine::engine::boost_trial::gates_allow;
    use apollo_engine::engine::exploration_scheduler::ExplorationGates;
    let safe = ExplorationGates::healthy();
    assert!(gates_allow(&safe));
    for change in [
        |g: &mut ExplorationGates| g.audio_output_active = true,
        |g: &mut ExplorationGates| g.media_available = false,
        |g: &mut ExplorationGates| g.target_foreground = true,
        |g: &mut ExplorationGates| g.recovery_required = true,
        |g: &mut ExplorationGates| g.identity_recheck_ok = false,
        |g: &mut ExplorationGates| g.thermal_available = false,
        |g: &mut ExplorationGates| g.memory_pressure = f64::NAN,
        |g: &mut ExplorationGates| g.kill_switch = true,
        |g: &mut ExplorationGates| g.speculation_allowed = false,
        |g: &mut ExplorationGates| g.target_protected = true,
        |g: &mut ExplorationGates| g.interactive_lease_active = true,
        |g: &mut ExplorationGates| g.coalition_conflict = true,
    ] {
        let mut gates = safe;
        change(&mut gates);
        assert!(!gates_allow(&gates));
    }
}

fn context() -> TrialContext {
    TrialContext {
        healthy: true,
        activity_hash: 11,
        stratum_hash: 7,
        world: WorldIdentity {
            daemon_epoch: 42,
            revision: 10,
            capability_revision: 1,
            session_revision: 1,
            ..WorldIdentity::default()
        },
    }
}

fn scope() -> BoostScope {
    BoostScope {
        pid: 123,
        start_sec: 88,
        start_usec: 9,
        action_key: "boost:WindowServer".into(),
    }
}

#[test]
fn new_boost_family_is_not_enabled_by_existing_canary_consent() {
    let mut trial = BoostTrial::new(42);
    for cycle in 1..1000 {
        assert!(trial.offer(scope(), context(), cycle, 2, 3).is_none());
    }
    assert_eq!(trial.status().sampled, 0);
    assert_eq!(trial.status().state, "opt-in-required");
}

#[test]
fn revision_advances_but_context_boundary_cancels_without_credit() {
    let mut trial = BoostTrial::new(42);
    trial.set_enabled(true);
    let cycle = (1..2000)
        .find(|cycle| trial.offer(scope(), context(), *cycle, 2, 3).is_some())
        .expect("deterministic seeded stream samples an opportunity");
    let mut next = context();
    next.world.revision += 1;
    trial.maintain(cycle + 1, next, true, 0);
    assert!(trial.is_open());
    next.world.session_revision += 1;
    trial.maintain(cycle + 2, next, true, 0);
    assert!(!trial.is_open());
    assert_eq!(trial.status().censored, 1);
    assert_eq!(trial.status().verification.accepted_pairs, 0);
}

#[test]
fn incomplete_first_arm_never_serves_a_complement_or_extends_deadline() {
    let mut trial = BoostTrial::new(42);
    trial.set_enabled(true);
    let cycle = (1..2000)
        .find(|cycle| trial.offer(scope(), context(), *cycle, 2, 3).is_some())
        .unwrap();
    for later in [cycle, cycle + 1, cycle + 4] {
        assert!(trial.offer(scope(), context(), later, 4, 5).is_none());
    }
    trial.expire(cycle + 241);
    assert!(!trial.is_open());
    assert_eq!(trial.status().censored, 1);
    assert_eq!(trial.status().blocker, "deadline");
}

#[test]
fn load_outcomes_may_change_inside_an_arm_but_not_the_complement_stratum() {
    let (mut trial, cycle, first) = sampled(3);
    let mut ledger = DecisionLedger::new();
    let mut changed = context();
    changed.stratum_hash = 999;
    trial.maintain(cycle + 1, changed, true, 0);
    assert!(
        trial.is_open(),
        "the treatment's effect is not itself a censor"
    );
    settle_arm(&mut trial, &mut ledger, first, cycle);
    assert!(trial.offer(scope(), changed, cycle + 6, 4, 5).is_none());
    assert!(trial.offer(scope(), context(), cycle + 6, 4, 5).is_some());
}

#[test]
fn exact_undo_and_the_exact_parent_are_required_before_next_arm() {
    let (mut trial, cycle, mut first) = sampled(2);
    let mut ledger = DecisionLedger::new();
    if first.withhold {
        settle_arm(&mut trial, &mut ledger, first, cycle);
        first = trial.offer(scope(), context(), cycle + 6, 4, 5).unwrap();
    }
    let arm_cycle = if trial.active_assignment().unwrap().correlation == 5 {
        cycle + 6
    } else {
        cycle
    };
    let effects = vec![AppliedEffect::Nice { pid: 123, prior: 0 }];
    trial.dispatched(
        first.correlation,
        ActuatorDecisionOutcome::Applied,
        effects.clone(),
    );
    let mut events = CycleDecisionEvents::default();
    events.push(
        ActuatorDecisionEvent::local(
            "boost:WindowServer",
            "WindowServer:pid:123",
            arm_cycle,
            ActuatorDecisionOutcome::Applied,
            "actuation-broker",
            "trial",
        )
        .with_correlation(first.correlation),
    );
    let episodes = ledger.ingest_cycle_events(&mut events);
    trial.observe_decisions(&episodes);
    trial.observe_sample(LabUtilitySample {
        decision_id: first.correlation,
        utility_micros: 200,
        resolved_cycle: arm_cycle + 3,
        confounded: false,
        quality: 1.0,
    });
    trial.observe_restore(&ReconcileReceipt {
        effect: effects[0],
        disposition: ReconcileDisposition::Reverted,
        parent_decision_id: Some(apollo_engine::engine::decision_ledger::DecisionId(999)),
        reason: ReversionReason::Unknown,
    });
    trial.maintain(arm_cycle + 4, context(), true, 1);
    assert_eq!(trial.status().state, "waiting-undo");
    assert_eq!(trial.status().verification.accepted_pairs, 0);
    // The exact parent and effect confirm the undo; even then the second arm
    // cannot close while the ledger still reports a tracked effect.
    trial.observe_restore(&ReconcileReceipt {
        effect: effects[0],
        disposition: ReconcileDisposition::Reverted,
        parent_decision_id: Some(episodes[0].id),
        reason: ReversionReason::Unknown,
    });
    trial.maintain(arm_cycle + 5, context(), true, 1);
    assert_eq!(trial.status().state, "waiting-undo");
    assert_eq!(trial.status().verification.accepted_pairs, 0);
}

#[test]
fn resetting_mach_defaults_is_not_an_exact_undo_for_a_boost_trial() {
    let (mut trial, cycle, mut arm) = sampled(2);
    if arm.withhold {
        settle_arm(&mut trial, &mut DecisionLedger::new(), arm, cycle);
        arm = trial.offer(scope(), context(), cycle + 6, 4, 5).unwrap();
    }
    trial.dispatched(
        arm.correlation,
        ActuatorDecisionOutcome::Applied,
        vec![
            AppliedEffect::Nice { pid: 123, prior: 0 },
            AppliedEffect::TaskQoS { pid: 123 },
        ],
    );
    assert!(!trial.is_open());
    assert_eq!(trial.status().blocker, "treatment-no-exact-undo");
    assert_eq!(trial.status().verification.accepted_pairs, 0);
}

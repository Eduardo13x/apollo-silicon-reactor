//! Controlled RSI pipeline: a synthetic candidate may reach G1 only through
//! MutationAuthority, then roll back to G0 through the public rollback API.

use apollo_engine::engine::rsi::{
    foundry_proposal, replay_episodes, CanaryTickSample, CandidateId, MutationAuthority,
    PromotionGuards, RollbackReason, RsiClock, RsiLifecycle, RsiRuntime, PROMOTION_P95_MS,
};

fn clock(cycle: u64) -> RsiClock {
    RsiClock {
        cycle,
        unix_ms: 1_000 + cycle * 3_000,
    }
}

fn sample_for(runtime: &RsiRuntime, pressure: f64) -> CanaryTickSample {
    if runtime.optional_budget_scale() < 0.999 {
        let mut sample = CanaryTickSample::overlay(16.0, 6.0, pressure);
        sample.fluidity = 0.82;
        sample
    } else {
        CanaryTickSample::overlay(24.0, 8.0, pressure)
    }
}

fn remember_replay(runtime: &mut RsiRuntime) {
    for episode in replay_episodes(1) {
        runtime.remember_episode(episode);
    }
}

fn lifecycle(runtime: &RsiRuntime) -> RsiLifecycle {
    match runtime.status().lifecycle.as_str() {
        "proposed" => RsiLifecycle::Proposed,
        "materializing" => RsiLifecycle::Materializing,
        "shadow" => RsiLifecycle::Shadow,
        "canary-pending" => RsiLifecycle::CanaryPending,
        "canary-running" => RsiLifecycle::CanaryRunning,
        "evidence-pending" => RsiLifecycle::EvidencePending,
        "survival-pending" => RsiLifecycle::SurvivalPending,
        "promotion-pending" => RsiLifecycle::PromotionPending,
        "promoted" => RsiLifecycle::Promoted,
        other => panic!("unexpected lifecycle {other}"),
    }
}

fn ingest_to_canary_running(runtime: &mut RsiRuntime, start: u64) -> u64 {
    remember_replay(runtime);
    runtime
        .ingest_proposal(foundry_proposal(start, -0.10), clock(start))
        .unwrap();
    assert_eq!(lifecycle(runtime), RsiLifecycle::Proposed);
    let mut cycle = start + 1;
    let mut saw = Vec::new();
    for _ in 0..8 {
        let before = lifecycle(runtime);
        runtime.pump(clock(cycle), None);
        let after = lifecycle(runtime);
        if after != before {
            saw.push(after);
        }
        cycle += 1;
        if after == RsiLifecycle::CanaryRunning {
            break;
        }
    }
    assert_eq!(
        saw,
        [
            RsiLifecycle::Materializing,
            RsiLifecycle::Shadow,
            RsiLifecycle::CanaryPending,
            RsiLifecycle::CanaryRunning,
        ],
        "pump must not skip a pre-canary gate: {saw:?}"
    );
    cycle
}

fn run_canary_until(runtime: &mut RsiRuntime, mut cycle: u64, want: RsiLifecycle) -> u64 {
    // Match the production paired-window contract in `rsi.rs`: each stratum
    // needs enough dwell to complete both treatment and withheld-control arms.
    // Changing strata resets partial arm totals, so 10 ticks was a stale
    // fixture that could never satisfy the current evidence contract.
    for i in 0..48 {
        let pressure = if i < 18 { 0.20 } else { 0.45 };
        runtime.pump(clock(cycle), Some(sample_for(runtime, pressure)));
        cycle += 1;
        if lifecycle(runtime) == want {
            return cycle;
        }
    }
    panic!(
        "canary did not reach {want:?}, last={:?}",
        lifecycle(runtime)
    );
}

fn pump_to_promotable(runtime: &mut RsiRuntime, start: u64) -> (CandidateId, u64, u64) {
    let mut cycle = ingest_to_canary_running(runtime, start);
    cycle = run_canary_until(runtime, cycle, RsiLifecycle::EvidencePending);
    assert_eq!(lifecycle(runtime), RsiLifecycle::EvidencePending);
    runtime.pump(clock(cycle), None);
    cycle += 1;
    assert_eq!(lifecycle(runtime), RsiLifecycle::SurvivalPending);
    runtime.pump(clock(cycle), None);
    cycle += 1;
    assert_eq!(lifecycle(runtime), RsiLifecycle::PromotionPending);
    let (id, hash) = runtime.promotable_pair().expect("promotable pair");
    (id, hash, cycle)
}

#[test]
fn pump_traverses_every_gate_then_authority_reaches_g1() {
    let mut runtime = RsiRuntime::new();
    let mut cycle = ingest_to_canary_running(&mut runtime, 10);
    let status = runtime.status();
    assert_eq!(status.evidence_grade, "promising");
    assert_eq!(status.promotion_blocker, "insufficient-canary-windows");
    assert_eq!(status.active_generation, 0);
    assert_eq!(status.causal, "pending");

    cycle = run_canary_until(&mut runtime, cycle, RsiLifecycle::EvidencePending);
    let status = runtime.status();
    assert_eq!(status.evidence_grade, "replicated");
    assert_eq!(status.promotion_blocker, "causal-support-missing");
    assert_eq!(runtime.active_generation().0, 0);

    runtime.pump(clock(cycle), None);
    cycle += 1;
    let status = runtime.status();
    assert_eq!(status.lifecycle, "survival-pending");
    assert_eq!(status.causal, "supported");
    assert!(status.bounded);
    assert!(!status.survival_ok);
    assert_eq!(status.promotion_blocker, "survival-not-ready");
    assert_eq!(runtime.active_generation().0, 0);

    runtime.pump(clock(cycle), None);
    cycle += 1;
    let status = runtime.status();
    assert_eq!(status.lifecycle, "promotion-pending");
    assert_eq!(status.evidence_grade, "promotable");
    assert!(status.survival_ok);
    assert!(status.shadow_ok);
    assert!(status.artifact_hash_ok);
    assert_eq!(status.promotion_blocker, "await-auth");
    assert_eq!(runtime.active_generation().0, 0);

    runtime.pump(clock(cycle), None);
    assert_eq!(runtime.active_generation().0, 0, "pump must not promote");

    let (id, hash) = runtime.promotable_pair().unwrap();
    let generation = MutationAuthority::consider(
        &mut runtime,
        id,
        hash,
        clock(cycle + 1),
        PromotionGuards::nominal(),
    )
    .expect("authority promote");
    assert_eq!(generation.0, 1);
    assert_eq!(runtime.active_generation().0, 1);
    assert!(runtime.status().promotion_blocker.is_empty());
}

#[test]
fn incomplete_canary_stays_g0() {
    let mut runtime = RsiRuntime::new();
    let cycle = ingest_to_canary_running(&mut runtime, 10);
    runtime.pump(clock(cycle), Some(sample_for(&runtime, 0.20)));
    assert_eq!(runtime.active_generation().0, 0);
    assert!(runtime.promotable_pair().is_none());
    assert_eq!(
        runtime.status().promotion_blocker,
        "insufficient-canary-windows"
    );
}

#[test]
fn live_guards_refuse_promotable_candidates_before_g1() {
    let cases = [
        (
            "thermal-guard",
            PromotionGuards {
                thermal: true,
                ..PromotionGuards::nominal()
            },
        ),
        (
            "fluidity-guard",
            PromotionGuards {
                fluidity_degraded: true,
                ..PromotionGuards::nominal()
            },
        ),
        (
            "swap-guard",
            PromotionGuards {
                swap_danger: true,
                ..PromotionGuards::nominal()
            },
        ),
        (
            "p95-guard",
            PromotionGuards {
                p95_ms: PROMOTION_P95_MS,
                ..PromotionGuards::nominal()
            },
        ),
    ];
    for (reason, guards) in cases {
        let mut runtime = RsiRuntime::new();
        let (id, hash, cycle) = pump_to_promotable(&mut runtime, 10);
        assert_eq!(
            MutationAuthority::consider(&mut runtime, id, hash, clock(cycle), guards).unwrap_err(),
            reason
        );
        assert_eq!(runtime.active_generation().0, 0);
        assert_eq!(runtime.status().promotion_blocker, reason);
    }
}

#[test]
fn each_survival_rollback_returns_g1_to_g0_and_scars_the_artifact() {
    for reason in [
        RollbackReason::Thermal,
        RollbackReason::Fluidity,
        RollbackReason::Regression,
        RollbackReason::Latency,
    ] {
        let mut runtime = RsiRuntime::new();
        let (id, hash, cycle) = pump_to_promotable(&mut runtime, 10);
        MutationAuthority::consider(
            &mut runtime,
            id,
            hash,
            clock(cycle),
            PromotionGuards::nominal(),
        )
        .unwrap();
        assert_eq!(runtime.active_generation().0, 1);
        let target = runtime.rollback(reason, clock(cycle + 1)).unwrap();
        assert_eq!(target.0, 0);
        assert_eq!(runtime.active_generation().0, 0);
        assert_eq!(runtime.status().rollbacks, 1);
        let err = MutationAuthority::consider(
            &mut runtime,
            id,
            hash,
            clock(cycle + 2),
            PromotionGuards::nominal(),
        )
        .unwrap_err();
        assert!(
            err == "not-promotion-pending" || err == "mutation-budget",
            "rolled-back candidate must not re-enter G1 this hour: {err}"
        );
        assert_eq!(runtime.active_generation().0, 0);
    }
}

#[test]
fn scar_and_checkpoint_survive_restart_and_refuse_the_same_artifact() {
    let mut runtime = RsiRuntime::new();
    let (id, hash, cycle) = pump_to_promotable(&mut runtime, 10);
    MutationAuthority::consider(
        &mut runtime,
        id,
        hash,
        clock(cycle),
        PromotionGuards::nominal(),
    )
    .unwrap();
    runtime
        .rollback(RollbackReason::Thermal, clock(cycle + 1))
        .unwrap();

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rsi.json");
    runtime.persist_atomic(&path).unwrap();
    let mut restored = RsiRuntime::load(&path).unwrap();
    assert_eq!(restored.active_generation().0, 0);
    assert_eq!(restored.status().rollbacks, 1);

    remember_replay(&mut restored);
    let again = restored
        .ingest_proposal(foundry_proposal(10_000, -0.10), clock(10_000))
        .unwrap();
    restored.materialize(again, clock(10_001), None).unwrap();
    restored
        .replay(again, &replay_episodes(10_002), clock(10_002))
        .unwrap();
    restored.record_shadow(again, 7.2, clock(10_003)).unwrap();
    restored.start_canary(again, clock(10_004)).unwrap();
    let mut next = 10_005u64;
    for i in 0..48 {
        let pressure = if i < 18 { 0.20 } else { 0.45 };
        let stage = restored
            .canary_tick(again, sample_for(&restored, pressure), clock(next))
            .unwrap();
        next += 1;
        if stage == RsiLifecycle::EvidencePending {
            break;
        }
    }
    assert_eq!(
        restored.attribute_and_survive(again, clock(next)).unwrap(),
        RsiLifecycle::SurvivalPending
    );
    next += 1;
    assert_eq!(
        restored.attribute_and_survive(again, clock(next)).unwrap(),
        RsiLifecycle::PromotionPending
    );
    let hash2 = restored.promotable_pair().unwrap().1;
    assert_eq!(hash2, hash);
    assert_eq!(
        MutationAuthority::consider(
            &mut restored,
            again,
            hash2,
            clock(next + 1),
            PromotionGuards::nominal()
        )
        .unwrap_err(),
        "scarred-mutation"
    );
    assert_eq!(restored.active_generation().0, 0);
}

#[test]
fn crash_before_activation_retries_consider_once() {
    let mut runtime = RsiRuntime::new();
    let (id, hash, cycle) = pump_to_promotable(&mut runtime, 10);
    assert_eq!(runtime.status().lifecycle, "promotion-pending");

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rsi.json");
    runtime.persist_atomic(&path).unwrap();
    let mut restored = RsiRuntime::load(&path).unwrap();
    assert_eq!(restored.active_generation().0, 0);
    assert_eq!(restored.promotable_pair(), Some((id, hash)));
    MutationAuthority::consider(
        &mut restored,
        id,
        hash,
        clock(cycle + 1),
        PromotionGuards::nominal(),
    )
    .unwrap();
    assert_eq!(restored.active_generation().0, 1);
    restored.persist_atomic(&path).unwrap();
    let mut again = RsiRuntime::load(&path).unwrap();
    assert_eq!(again.active_generation().0, 1);
    assert!(again.promotable_pair().is_none());
    let err = MutationAuthority::consider(
        &mut again,
        id,
        hash,
        clock(cycle + 2),
        PromotionGuards::nominal(),
    )
    .unwrap_err();
    assert!(
        err == "not-promotion-pending" || err == "mutation-budget",
        "a restored G1 must not be promoted again: {err}"
    );
    assert_eq!(again.active_generation().0, 1);
}

#[test]
fn repeated_consider_does_not_duplicate_g1() {
    let mut runtime = RsiRuntime::new();
    let (id, hash, cycle) = pump_to_promotable(&mut runtime, 10);
    MutationAuthority::consider(
        &mut runtime,
        id,
        hash,
        clock(cycle),
        PromotionGuards::nominal(),
    )
    .unwrap();
    assert_eq!(runtime.active_generation().0, 1);
    assert_eq!(runtime.status().promoted, 1);
    let err = MutationAuthority::consider(
        &mut runtime,
        id,
        hash,
        clock(cycle + 1),
        PromotionGuards::nominal(),
    )
    .unwrap_err();
    assert!(
        err == "not-promotion-pending" || err == "mutation-budget",
        "second consider must not mint G2: {err}"
    );
    assert_eq!(runtime.active_generation().0, 1);
    assert_eq!(runtime.status().promoted, 1);
}

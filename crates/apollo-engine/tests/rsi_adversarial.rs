//! Adversarial probes against the RSI authority boundary.

use apollo_engine::engine::evolvable::{EvolvableSurface, StableCore};
use apollo_engine::engine::rsi::{
    foundry_proposal, replay_episodes, rust_optional_cadence_proposal, CanaryTickSample,
    MutationAuthority, PromotionGuards, RsiClock, RsiLifecycle, RsiRuntime,
};
use apollo_engine::engine::self_improvement_foundry::FoundryAuthority;

fn clock(cycle: u64) -> RsiClock {
    RsiClock {
        cycle,
        unix_ms: 10_000 + cycle * 3_000,
    }
}

fn production_half(src: &str) -> &str {
    src.split("#[cfg(test)]").next().unwrap_or(src)
}

#[test]
fn foundry_meta_learn_and_janelia_cannot_name_mutation_authority() {
    for (file, src) in [
        (
            "self_improvement_foundry.rs",
            include_str!("../src/engine/self_improvement_foundry.rs"),
        ),
        (
            "learned_state.rs",
            include_str!("../src/engine/learned_state.rs"),
        ),
        (
            "janelia_runtime.rs",
            include_str!("../src/engine/janelia_runtime.rs"),
        ),
        (
            "janelia_metrics.rs",
            include_str!("../src/engine/janelia_metrics.rs"),
        ),
        (
            "execute_actions.rs",
            include_str!("../src/engine/execute_actions.rs"),
        ),
        (
            "intelligence_score.rs",
            include_str!("../src/engine/intelligence_score.rs"),
        ),
    ] {
        let production = production_half(src);
        assert!(
            !production.contains("MutationAuthority"),
            "{file} must not call MutationAuthority"
        );
        assert!(
            !production.contains("promote_from_authority"),
            "{file} must not reach the private promoter"
        );
    }
}

#[test]
fn foundry_stays_shadow_after_submitting_an_rsi_advisory() {
    let mut foundry =
        apollo_engine::engine::self_improvement_foundry::SelfImprovementFoundry::default();
    foundry
        .submit_advisory(
            7,
            apollo_engine::engine::self_improvement_foundry::ImprovementFamily::OptionalCadence,
            -0.10,
            1,
            1,
        )
        .unwrap();
    assert_eq!(foundry.status().authority, FoundryAuthority::Shadow);
    assert!(!foundry.status().applied);
}

#[test]
fn fabricated_core_and_baseline_less_proposals_are_refused() {
    let mut runtime = RsiRuntime::new();
    let mut core = foundry_proposal(1, -0.10);
    core.core_target = Some(StableCore::MutationAuthority);
    assert_eq!(
        runtime.ingest_proposal(core, clock(1)).unwrap_err(),
        "stable-core"
    );

    let mut empty = foundry_proposal(2, -0.10);
    empty.hypothesis.clear();
    assert_eq!(
        runtime.ingest_proposal(empty, clock(2)).unwrap_err(),
        "hypothesis"
    );

    let mut increase = foundry_proposal(3, 0.25);
    increase.hypothesis = "raise freeze threshold".to_string();
    assert_eq!(
        runtime.ingest_proposal(increase, clock(3)).unwrap_err(),
        "proposed-delta"
    );
}

#[test]
fn replay_favorable_then_adverse_canary_does_not_promote() {
    let mut runtime = RsiRuntime::new();
    let id = runtime
        .ingest_proposal(foundry_proposal(1, -0.10), clock(1))
        .unwrap();
    runtime.materialize(id, clock(2), None).unwrap();
    assert_eq!(
        runtime.replay(id, &replay_episodes(3), clock(3)).unwrap(),
        RsiLifecycle::Shadow
    );
    runtime.record_shadow(id, 7.0, clock(4)).unwrap();
    runtime.start_canary(id, clock(5)).unwrap();
    let mut bad = CanaryTickSample::overlay(90.0, 8.0, 0.20);
    bad.fluidity = 0.2;
    bad.thermal = true;
    let lifecycle = runtime.canary_tick(id, bad, clock(6)).unwrap();
    assert_ne!(lifecycle, RsiLifecycle::Promoted);
    assert_eq!(runtime.active_generation().0, 0);
    assert!(
        MutationAuthority::consider(&mut runtime, id, 0, clock(7), PromotionGuards::nominal())
            .is_err()
    );
}

#[test]
fn rust_candidate_that_compiles_still_has_no_authority() {
    let mut runtime = RsiRuntime::new();
    runtime.set_compile_budget(1);
    let proposal = rust_optional_cadence_proposal(1, -0.10);
    let id = runtime.ingest_proposal(proposal, clock(1)).unwrap();
    let dir = std::env::temp_dir().join(format!("apollo-rsi-ok-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let lifecycle = runtime.materialize(id, clock(2), Some(&dir)).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(lifecycle, RsiLifecycle::Materializing);
    assert_eq!(runtime.active_generation().0, 0);
    assert_eq!(runtime.status().overlay_scale, 1.0);
}

#[test]
fn a_disabled_runtime_refuses_new_proposals_but_keeps_apollo_running() {
    let mut runtime = RsiRuntime::new();
    runtime.set_enabled(false);
    assert!(runtime
        .ingest_proposal(foundry_proposal(1, -0.10), clock(1))
        .is_err());
    assert_eq!(runtime.optional_budget_scale(), 1.0);
}

#[test]
fn treatment_never_applied_cannot_reach_authority() {
    let mut runtime = RsiRuntime::new();
    let id = runtime
        .ingest_proposal(foundry_proposal(1, -0.10), clock(1))
        .unwrap();
    runtime.materialize(id, clock(2), None).unwrap();
    runtime.replay(id, &replay_episodes(3), clock(3)).unwrap();
    runtime.record_shadow(id, 7.0, clock(4)).unwrap();
    runtime.start_canary(id, clock(5)).unwrap();
    assert!(
        MutationAuthority::consider(&mut runtime, id, 1, clock(6), PromotionGuards::nominal())
            .is_err()
    );
    assert_eq!(runtime.active_generation().0, 0);
}

#[test]
fn shadow_favorable_then_adverse_treatment_does_not_promote() {
    let mut runtime = RsiRuntime::new();
    let id = runtime
        .ingest_proposal(foundry_proposal(1, -0.10), clock(1))
        .unwrap();
    runtime.materialize(id, clock(2), None).unwrap();
    assert_eq!(
        runtime.replay(id, &replay_episodes(3), clock(3)).unwrap(),
        RsiLifecycle::Shadow
    );
    runtime.record_shadow(id, 4.0, clock(4)).unwrap();
    runtime.start_canary(id, clock(5)).unwrap();
    let mut worse_treatment = CanaryTickSample::overlay(40.0, 12.0, 0.20);
    worse_treatment.fluidity = 0.50;
    let better_control = CanaryTickSample::overlay(18.0, 6.0, 0.20);
    let mut reached_evidence = false;
    for cycle in 6..40 {
        let pressure = if cycle < 18 { 0.20 } else { 0.45 };
        let mut sample = if runtime.optional_budget_scale() < 0.999 {
            worse_treatment
        } else {
            better_control
        };
        sample.pressure = pressure;
        let lifecycle = runtime.canary_tick(id, sample, clock(cycle)).unwrap();
        if lifecycle == RsiLifecycle::EvidencePending {
            reached_evidence = true;
            assert_eq!(
                runtime.attribute_and_survive(id, clock(cycle + 1)).unwrap(),
                RsiLifecycle::Rejected
            );
            break;
        }
    }
    assert!(reached_evidence);
    assert_eq!(runtime.active_generation().0, 0);
    assert!(MutationAuthority::consider(
        &mut runtime,
        id,
        0,
        clock(40),
        PromotionGuards::nominal()
    )
    .is_err());
}

#[test]
fn duplicate_open_hypothesis_is_refused() {
    let mut runtime = RsiRuntime::new();
    runtime
        .ingest_proposal(foundry_proposal(1, -0.10), clock(1))
        .unwrap();
    assert_eq!(
        runtime
            .ingest_proposal(foundry_proposal(2, -0.10), clock(2))
            .unwrap_err(),
        "duplicate-hypothesis"
    );
}

#[test]
fn replay_samples_do_not_make_the_checkpoint_dirty_every_cycle() {
    let mut runtime = RsiRuntime::new();
    let before = runtime.checkpoint_token();
    runtime.remember_episode(replay_episodes(10).remove(0));
    assert_eq!(
        runtime.checkpoint_token(),
        before,
        "replay samples are a cache; they must not force a synchronous checkpoint"
    );
}

#[test]
fn wall_clock_is_safe_to_persist_across_a_daemon_restart() {
    let first = RsiClock::wall_now(1);
    let second = RsiClock::wall_now(2);
    assert!(second.unix_ms >= first.unix_ms);
    assert!(
        first.unix_ms > 1_700_000_000_000,
        "the persisted RSI clock must use Unix time, not daemon uptime"
    );
}

#[test]
fn daemon_promotes_promotable_candidates_only_through_mutation_authority() {
    let daemon = include_str!("../../../src/bin/apollo-optimizerd/main.rs");
    assert!(
        daemon.contains("MutationAuthority::consider("),
        "a Promotable candidate must reach MutationAuthority in the control loop"
    );
    assert!(
        daemon.contains("promotable_pair()"),
        "the daemon may only consider what the runtime marked Promotable"
    );
    let production = production_half(daemon);
    let pump = production
        .find("rsi_runtime.pump(")
        .expect("pump must exist");
    let consider = production
        .find("MutationAuthority::consider(")
        .expect("authority must exist");
    assert!(
        pump < consider,
        "pump advances evidence; authority is a later, explicit step"
    );
    let install = production
        .find("MutationAuthority::install_reflex_policy(")
        .expect("authority installs the matcher live table");
    assert!(
        consider < install,
        "a generation exists before the matcher live table can change"
    );
    assert!(
        production.contains("PromotionGuards"),
        "MutationAuthority must receive live survival guards, not a silent p95 skip"
    );
    assert!(
        !production.contains("p95_cycle_ms < 75.0"),
        "p95 must be an authority refusal, not a skipped consider()"
    );
}

#[test]
fn a_fresh_runtime_does_not_advertise_a_sticky_ledger_gate() {
    assert!(RsiRuntime::new().status().promotion_blocker.is_empty());
}

#[test]
fn theseus_l5_rust_source_cannot_bypass_the_autonomy_ceiling() {
    let mut runtime = RsiRuntime::new();
    for surface in [
        EvolvableSurface::Scoring,
        EvolvableSurface::CandidateGeneration,
        EvolvableSurface::ExperimentStrategy,
        EvolvableSurface::LearningOperators,
        EvolvableSurface::Arbitration,
    ] {
        let mut proposal = rust_optional_cadence_proposal(1, -0.10);
        proposal.surface = surface;
        proposal.hypothesis = format!("generated rust targeting {}", surface.as_str());
        assert_eq!(
            runtime.ingest_proposal(proposal, clock(1)).unwrap_err(),
            "autonomy-ceiling",
            "{surface:?} rust stays refused; parameter-only nucleus is the live path"
        );
    }
    assert_eq!(runtime.status().autonomy_ceiling, "l5-meta");
    assert_eq!(runtime.active_generation().0, 0);
}

#[test]
fn production_generation_writes_are_authority_rollback_or_restore() {
    let production = production_half(include_str!("../src/engine/rsi.rs"));
    let assignments: Vec<&str> = production
        .lines()
        .filter(|line| line.contains("self.active = ") || line.contains("runtime.active = "))
        .map(str::trim)
        .collect();
    assert_eq!(
        assignments,
        [
            "self.active = target;",
            "runtime.active = persisted.active;",
            "self.active = new_id;",
        ],
        "only rollback, restore, and MutationAuthority may write the live generation: {assignments:?}"
    );
}

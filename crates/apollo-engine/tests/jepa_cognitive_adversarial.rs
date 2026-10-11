//! Adversarial probes: JEPA / World Model / Router / Assistant never promote.

use apollo_engine::engine::assistant_api::{CognitiveCore, CognitiveRequest};
use apollo_engine::engine::evolvable::EvolvableSurface;
use apollo_engine::engine::jepa::{JepaObservation, JepaRuntime, PredictionKind};
use apollo_engine::engine::prediction_ledger::{PredictionLedger, PredictionRecord};
use apollo_engine::engine::rsi::{
    MutationAuthority, PromotionGuards, ProposalOrigin, RsiClock, RsiRuntime,
};
use apollo_engine::engine::world_model::{Imagined, WorldModel};

fn clock(cycle: u64) -> RsiClock {
    RsiClock {
        cycle,
        unix_ms: 10_000 + cycle * 3_000,
    }
}

fn obs(cycle: u64) -> JepaObservation {
    JepaObservation {
        cycle,
        unix_ms: 1_000 + cycle * 2_000,
        pressure: 0.4,
        memory: 0.4,
        qos: 0.9,
        ..JepaObservation::default()
    }
}

fn production_half(src: &str) -> &str {
    src.split("#[cfg(test)]").next().unwrap_or(src)
}

#[test]
fn jepa_world_model_router_foundry_and_assistant_cannot_name_mutation_authority() {
    for (file, src) in [
        ("jepa.rs", include_str!("../src/engine/jepa.rs")),
        (
            "world_model.rs",
            include_str!("../src/engine/world_model.rs"),
        ),
        (
            "cognitive_router.rs",
            include_str!("../src/engine/cognitive_router.rs"),
        ),
        (
            "assistant_api.rs",
            include_str!("../src/engine/assistant_api.rs"),
        ),
        (
            "self_improvement_foundry.rs",
            include_str!("../src/engine/self_improvement_foundry.rs"),
        ),
        (
            "prediction_ledger.rs",
            include_str!("../src/engine/prediction_ledger.rs"),
        ),
        (
            "companion_plane.rs",
            include_str!("../src/engine/companion_plane.rs"),
        ),
        (
            "value_scheduler.rs",
            include_str!("../src/engine/value_scheduler.rs"),
        ),
        (
            "companion_graph.rs",
            include_str!("../src/engine/companion_graph.rs"),
        ),
        (
            "survival_evolution.rs",
            include_str!("../src/engine/survival_evolution.rs"),
        ),
        (
            "dream_replay.rs",
            include_str!("../src/engine/dream_replay.rs"),
        ),
        (
            "cognitive_memory.rs",
            include_str!("../src/engine/cognitive_memory.rs"),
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
        assert!(
            !production.contains("execute_actions"),
            "{file} must not actuate"
        );
        assert!(!production.contains("SIGSTOP"), "{file} must not freeze");
        assert!(!production.contains("libc::kill"), "{file} must not signal");
    }
}

#[test]
fn jepa_proposal_stays_unpromoted_without_mutation_authority() {
    let mut runtime = RsiRuntime::new();
    let proposal = runtime
        .jepa_proposal(40, 0.40, 0.30, true)
        .expect("poorly modeled regime proposes");
    assert_eq!(proposal.origin, ProposalOrigin::Jepa);
    assert_eq!(proposal.surface, EvolvableSurface::PredictionCalibration);
    assert!(proposal.rust_source.is_none());
    let id = runtime.ingest_proposal(proposal, clock(40)).unwrap();
    assert!(MutationAuthority::consider(
        &mut runtime,
        id,
        1,
        clock(40),
        PromotionGuards::nominal(),
    )
    .is_err());
}

#[test]
fn assistant_cannot_promote_or_act() {
    let mut core = CognitiveCore::new();
    let _ = core.tick(obs(1), &["throttle:idle"], true, true, true);
    match core.handle(CognitiveRequest::RequestAction {
        action: "MutationAuthority".to_string(),
    }) {
        apollo_engine::engine::assistant_api::CognitiveReply::Action { accepted, .. } => {
            assert!(!accepted);
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn jepa_does_not_change_world_model_imagine_verdict() {
    let mut world = WorldModel::default();
    let before = world.imagine("throttle:idle");
    assert_eq!(before, Imagined::Unknown);
    let mut jepa = JepaRuntime::new();
    for cycle in 1..=10 {
        let _ = jepa.step(obs(cycle), "noop", PredictionKind::Observational);
    }
    world.attach_jepa_forecast(jepa.counterfactuals(obs(11), &["throttle:idle"]));
    world.set_runtime_cycle(11);
    assert_eq!(world.imagine("throttle:idle"), Imagined::Unknown);
    assert_eq!(
        world.observational_prediction(),
        Imagined::DoNothingDominates {
            predicted_drop: 0.0,
            natural_drift: 0.0,
        }
    );
    assert_eq!(
        world.interventional_prediction("throttle:idle"),
        Imagined::Unknown
    );
}

#[test]
fn prediction_ledger_orders_prediction_before_outcome() {
    let mut ledger = PredictionLedger::default();
    let id = ledger
        .record(PredictionRecord {
            id: 0,
            engine: "jepa".to_string(),
            model_version: 1,
            generation: 0,
            cycle: 1,
            unix_ms: 1000,
            state_hash: 1,
            latent_hash: 2,
            candidate: "noop".to_string(),
            kind: PredictionKind::Observational,
            horizon: 2,
            confidence: 0.4,
            uncertainty: 0.6,
            predicted: 0.3,
            observed: None,
            error: None,
            regime: 0.2,
            verdict: apollo_engine::engine::jepa::JepaVerdict::Unknown,
        })
        .unwrap();
    assert!(ledger.get(id).unwrap().observed.is_none());
    ledger.observe(id, 0.31, 3).unwrap();
    assert!(ledger.predicted_before_outcome(id));
}

#[test]
fn incompatible_jepa_generation_is_refused() {
    let mut runtime = JepaRuntime::new();
    runtime.set_generation(3);
    let mut bytes = runtime.to_bytes().unwrap();
    let json = String::from_utf8(bytes.clone()).unwrap();
    if json.contains("\"schema\":2") {
        bytes = json.replace("\"schema\":2", "\"schema\":99").into_bytes();
        assert_eq!(
            JepaRuntime::from_bytes(&bytes).unwrap_err(),
            "jepa-generation-incompatible"
        );
    }
}

#[test]
fn timeout_and_ood_are_fail_closed() {
    let mut nan = obs(1);
    nan.pressure = f64::NAN;
    let mut runtime = JepaRuntime::new();
    assert_eq!(
        runtime
            .step(nan, "noop", PredictionKind::Observational)
            .verdict,
        apollo_engine::engine::jepa::JepaVerdict::Abstain
    );
    let mut runtime = JepaRuntime::new();
    let _ = runtime.step(obs(1), "noop", PredictionKind::Observational);
    let stale = runtime.step(obs(20), "noop", PredictionKind::Observational);
    assert_eq!(
        stale.verdict,
        apollo_engine::engine::jepa::JepaVerdict::Stale
    );
}

#[test]
fn assistant_preference_is_not_consent_and_grant_still_cannot_act() {
    use apollo_engine::engine::assistant_api::CognitiveReply;
    let mut core = CognitiveCore::new();
    let _ = core.tick(obs(1), &["throttle:idle"], true, true, true);
    let goal = apollo_engine::engine::assistant_api::HumanGoal {
        id: 0,
        intent: "keep the machine fluid".to_string(),
        constraints: Vec::new(),
        priority: 1,
        deadline_cycle: None,
        allowed_actions: vec!["throttle:idle".to_string()],
        forbidden_actions: Vec::new(),
        risk_tolerance: 0.8,
        resource_budget: 0.2,
        success_criteria: "qos".to_string(),
    };
    assert!(matches!(
        core.handle(CognitiveRequest::ProposeGoal { goal }),
        CognitiveReply::GoalAccepted { .. }
    ));
    match core.handle(CognitiveRequest::TwinQuery) {
        CognitiveReply::Twin {
            grants,
            preferences,
            ..
        } => {
            assert_eq!(grants, 0);
            assert!(preferences >= 1);
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn sysctl_consent_verb_is_rejected() {
    use apollo_engine::engine::assistant_api::CognitiveReply;
    let mut core = CognitiveCore::new();
    match core.handle(CognitiveRequest::GrantConsent {
        verbs: vec!["sysctl".to_string()],
        ttl_cycles: 4,
        max_uses: 1,
    }) {
        CognitiveReply::Error { message } => assert_eq!(message, "unknown-consent-verb"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn non_finite_observation_abstains_fail_closed_with_a_named_reason() {
    let mut jepa = JepaRuntime::new();
    let mut observation = obs(1);
    observation.cpu = f64::NAN;
    let prediction = jepa.step(observation, "noop", PredictionKind::Observational);
    let status = jepa.status();
    assert_eq!(prediction.verdict.as_str(), "abstain");
    assert_eq!(status.verdict, "abstain");
    assert_eq!(status.abstain_reason, "non-finite");
    assert_eq!(status.inferences_attempted, 1);
    assert_eq!(status.inferences_accepted, 0);
    assert_eq!(status.last_success_cycle, 0);
    assert!(status.intent_abstain);
}

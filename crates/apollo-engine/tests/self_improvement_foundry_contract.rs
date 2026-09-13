use apollo_engine::engine::self_improvement_foundry::{
    FoundryAuthority, FoundryObservation, ImprovementFamily, SelfImprovementFoundry,
};

fn eligible_observation(cycle: u64) -> FoundryObservation {
    FoundryObservation {
        cycle,
        capability_revision: 7,
        continuity_allows_optional_work: true,
        optional_cost_ms: 8.0,
        realized_value: -0.2,
        staleness: 0,
    }
}

#[test]
fn costly_optional_work_creates_only_an_advisory_candidate() {
    let mut foundry = SelfImprovementFoundry::default();
    let status = foundry.observe(eligible_observation(1));

    assert_eq!(status.authority, FoundryAuthority::Shadow);
    assert_eq!(status.candidates, 1);
    assert_eq!(
        status.latest_family,
        Some(ImprovementFamily::OptionalCadence)
    );
    assert!(!status.applied);
}

#[test]
fn protected_or_stale_observation_never_creates_a_candidate() {
    let mut foundry = SelfImprovementFoundry::default();
    let mut observation = eligible_observation(1);
    observation.continuity_allows_optional_work = false;
    assert_eq!(foundry.observe(observation).candidates, 0);

    let mut stale = eligible_observation(2);
    stale.staleness = 3;
    assert_eq!(foundry.observe(stale).candidates, 0);
}

#[test]
fn invalid_measurements_are_rejected_without_authority_change() {
    let mut foundry = SelfImprovementFoundry::default();
    let mut observation = eligible_observation(1);
    observation.optional_cost_ms = f64::NAN;
    let status = foundry.observe(observation);

    assert_eq!(status.rejected_observations, 1);
    assert_eq!(status.authority, FoundryAuthority::Shadow);
    assert_eq!(status.candidates, 0);
}

#[test]
fn advisory_candidates_survive_a_restart_without_recording_process_content() {
    let mut foundry = SelfImprovementFoundry::default();
    foundry.observe(eligible_observation(1));
    let path = std::env::temp_dir().join(format!(
        "apollo-foundry-contract-{}-{}.json",
        std::process::id(),
        1
    ));
    let _ = std::fs::remove_file(&path);

    foundry
        .persist_atomic(&path)
        .expect("shadow state persists");
    let raw = std::fs::read_to_string(&path).expect("checkpoint exists");
    assert!(!raw.contains("pid"));
    assert!(!raw.contains("title"));
    assert_eq!(
        SelfImprovementFoundry::load(&path)
            .expect("checkpoint restores")
            .status()
            .candidates,
        1
    );
    let _ = std::fs::remove_file(path);
}

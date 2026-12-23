use apollo_engine::engine::decision_ledger::{
    ActuatorDecisionEvent, ActuatorDecisionOutcome, CycleDecisionEvents, DecisionLedger,
};
use apollo_engine::engine::telemetry_medallion::ActuatorFamily;

#[test]
fn every_real_family_is_reported_without_promoting_receipts_to_benefit() {
    let mut ledger = DecisionLedger::new();
    let mut events = CycleDecisionEvents::default();
    for family in ActuatorFamily::ALL {
        events.push(ActuatorDecisionEvent::local(
            format!("{}:test", family.as_str()),
            "test",
            1,
            ActuatorDecisionOutcome::Applied,
            "test",
            "local receipt",
        ));
    }
    ledger.ingest_cycle_events(&mut events);
    let status = ledger.effect_verification_snapshot(2, 7);
    assert_eq!(status.families.len(), 20);
    assert_eq!(status.applied, 20);
    assert_eq!(status.measured, 0);
    assert_eq!(status.pending, 20);
    assert_eq!(status.causal_claims, 0);
    assert!(status
        .families
        .iter()
        .all(|family| family.applied == 1 && family.measured == 0));
}

#[test]
fn retention_duplicates_do_not_inflate_measured_coverage() {
    let mut ledger = DecisionLedger::new();
    let mut events = CycleDecisionEvents::default();
    events.push(ActuatorDecisionEvent::local(
        "io_shaping:test",
        "test",
        1,
        ActuatorDecisionOutcome::Applied,
        "test",
        "local receipt",
    ));
    let episodes = ledger.ingest_cycle_events(&mut events);
    let mut persisted = serde_json::to_value(&ledger).unwrap();
    persisted["episodic"] = serde_json::to_value(&episodes).unwrap();
    let restored: DecisionLedger = serde_json::from_value(persisted).unwrap();
    let status = restored.effect_verification_snapshot(2, 7);
    assert_eq!(status.retained_decisions, 1);
    assert_eq!(status.applied, 1);
}

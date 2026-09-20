use apollo_engine::engine::audit_types::DecisionReason;
use apollo_engine::engine::cognitive_contract::{
    BoundedSupportSet, EvidenceOrigin, ExpertId, SignalFamily, UnifiedIntent,
};
use apollo_engine::engine::types::RootAction;

fn throttle(aggressive: bool) -> RootAction {
    RootAction::throttle_full(
        42,
        "Background Worker",
        aggressive,
        "pressure relief",
        100,
        7,
        DecisionReason::PressureContext,
    )
}

fn origin(correlation_group: u64, producer: ExpertId) -> EvidenceOrigin {
    EvidenceOrigin::try_new(10, SignalFamily::Memory, producer, correlation_group)
        .expect("valid evidence origin")
}

#[test]
fn changed_throttle_intensity_is_not_the_same_intent() {
    let soft = UnifiedIntent::from_root_action(&throttle(false)).expect("adaptive action");
    let hard = UnifiedIntent::from_root_action(&throttle(true)).expect("adaptive action");

    assert_ne!(soft.semantic_key(), hard.semantic_key());
}

#[test]
fn support_deduplicates_one_correlation_group() {
    let mut support = BoundedSupportSet::new();

    assert!(support.insert(origin(1, ExpertId::WorldModel)));
    assert!(!support.insert(origin(1, ExpertId::Jepa)));
    assert_eq!(support.len(), 1);
}

#[test]
fn support_rejects_zero_correlation_group() {
    assert_eq!(
        EvidenceOrigin::try_new(10, SignalFamily::Memory, ExpertId::WorldModel, 0),
        Err("correlation group must be nonzero")
    );
}

//! F3: freeze and boost are different capabilities. WindowServer and
//! coreaudiod must refuse freeze and still accept a boost.

use apollo_engine::engine::safety::{
    acceleration_permitted, freeze_is_permitted, AccelerationEligibility, DamageCapability,
    ProcessInterventionClass,
};

#[test]
fn windowserver_and_coreaudiod_are_freeze_blocked_and_boostable() {
    for name in ["WindowServer", "coreaudiod"] {
        assert!(
            freeze_is_permitted(name, &[], None).is_err(),
            "{name} must not be freezable"
        );
        assert!(acceleration_permitted(name), "{name} must remain boostable");
    }
}

#[test]
fn kernel_task_is_not_boostable() {
    assert!(freeze_is_permitted("kernel_task", &[], None).is_err());
    assert!(!acceleration_permitted("kernel_task"));
    assert!(!acceleration_permitted("launchd"));
}

#[test]
fn media_critical_is_reachable() {
    assert_eq!(
        ProcessInterventionClass::for_name("coreaudiod"),
        ProcessInterventionClass::MediaCritical
    );
    assert_eq!(
        ProcessInterventionClass::for_name("mediaserverd"),
        ProcessInterventionClass::MediaCritical
    );
}

#[test]
fn damage_capability_can_only_withdraw_freeze() {
    let granted = DamageCapability::from_name("rss-hog");
    assert!(granted.freeze_allowed());
    let withdrawn = granted.withdraw_freeze();
    assert!(!withdrawn.freeze_allowed());
}

#[test]
fn acceleration_eligibility_can_permit_but_not_emit() {
    let denied = AccelerationEligibility::from_name("Brave");
    assert!(!denied.boost_allowed());
    assert!(denied.permit_boost().boost_allowed());
}

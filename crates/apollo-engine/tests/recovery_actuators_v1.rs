//! C08 — actuator contracts with fake OS.

use apollo_engine::engine::recovery_actuators::{
    apply_native_fake, contracts, inspect_effect, preflight, ActuatorKind,
};
use apollo_engine::engine::recovery_errors::ErrorClass;
use apollo_engine::engine::recovery_telemetry::ScopedProcessIdentity;

#[test]
fn contracts_document_api_and_restore() {
    let c = contracts();
    assert!(c
        .iter()
        .any(|x| x.kind == ActuatorKind::ChromiumEcore && x.restorable));
    assert!(c
        .iter()
        .any(|x| x.kind == ActuatorKind::Boost && x.idempotent));
}

#[test]
fn api_ok_without_observable_effect_is_postcondition_failure() {
    let r = apply_native_fake(
        ActuatorKind::ChromiumEcore,
        true,
        "foreground",
        "background",
    );
    assert!(r.api_ok);
    assert!(!r.effect.matches_postcondition);
    assert_eq!(
        r.error.as_ref().map(|e| e.class),
        Some(ErrorClass::PostconditionFailed)
    );
}

#[test]
fn unsupported_permission_surfaces_error() {
    let r = apply_native_fake(ActuatorKind::Boost, false, "x", "foreground");
    assert!(!r.api_ok);
    assert_eq!(
        r.error.as_ref().map(|e| e.class),
        Some(ErrorClass::PermissionDenied)
    );
}

#[test]
fn qos_preference_is_not_execution_location() {
    // Preference "background" vs observed "utility" → not verified.
    let effect = inspect_effect(ActuatorKind::ChromiumEcore, "utility");
    assert!(!effect.matches_postcondition);
}

#[test]
fn preflight_blocks_windowserver() {
    let id = ScopedProcessIdentity {
        boot_id: "b".into(),
        pid: 1,
        start_sec: 1,
        start_usec: 0,
        executable: "WindowServer".into(),
        application_id: None,
    };
    assert!(!preflight(ActuatorKind::Boost, &id).ok);
}

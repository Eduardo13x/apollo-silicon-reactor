//! C07 — error classification / retry.

use apollo_engine::engine::recovery_errors::{
    ErrorClass, RetryDecision, classify, classify_chromium_ecore_detail, retry_policy,
};

#[test]
fn chromium_ecore_blockreason_stays_visible() {
    let err = classify_chromium_ecore_detail("PreconditionViolated(PortHub)");
    assert_eq!(err.capability, "chromium_ecore");
    assert_eq!(err.class, ErrorClass::Unknown);
    assert!(err.diagnostic.contains("PreconditionViolated"));
    assert_ne!(err.native_code, "OK");
}

#[test]
fn matrix_classes_are_concrete() {
    let cases = [
        ("ENOTSUP unsupported", ErrorClass::Unsupported),
        ("EPERM permission", ErrorClass::PermissionDenied),
        ("ESRCH process gone", ErrorClass::ProcessGone),
        ("pid recycled identity", ErrorClass::IdentityChanged),
        ("stale context", ErrorClass::StaleContext),
        ("ETIMEDOUT timeout", ErrorClass::Timeout),
        ("conflict ownership", ErrorClass::Conflict),
        ("postcondition failed", ErrorClass::PostconditionFailed),
        ("uncertain unknown ack", ErrorClass::Uncertain),
        ("weird garbanzo", ErrorClass::Unknown),
    ];
    for (native, class) in cases {
        assert_eq!(classify(native, "apply", "boost").class, class);
    }
}

#[test]
fn permanent_errors_do_not_retry() {
    let e = classify("EPERM permission", "apply", "boost");
    assert_eq!(retry_policy(&e, 0, 1000), RetryDecision::DoNotRetry);
}

#[test]
fn unknown_suppresses_capability_not_retry_storm() {
    let e = classify("weird", "apply", "chromium_ecore");
    assert_eq!(retry_policy(&e, 0, 1000), RetryDecision::SuppressCapability);
}

#[test]
fn uncertain_goes_to_reconcile() {
    let e = classify("uncertain", "apply", "boost");
    assert_eq!(retry_policy(&e, 0, 1000), RetryDecision::Reconcile);
}

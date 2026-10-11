//! Actuator effect contracts (plan C08) — fake OS adapters only in unit tests.

use crate::engine::recovery_errors::{classify, ErrorClass, ExecutionError};
use crate::engine::recovery_telemetry::ScopedProcessIdentity;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActuatorKind {
    Boost,
    ChromiumEcore,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreflightResult {
    pub ok: bool,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectState {
    pub observed: String,
    pub matches_postcondition: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct NativeResult {
    pub api_ok: bool,
    pub effect: EffectState,
    pub error: Option<ExecutionError>,
}

pub fn preflight(kind: ActuatorKind, identity: &ScopedProcessIdentity) -> PreflightResult {
    if identity.executable.eq_ignore_ascii_case("WindowServer") {
        return PreflightResult {
            ok: false,
            reason: "critical role".into(),
        };
    }
    if identity.pid == 0 {
        return PreflightResult {
            ok: false,
            reason: "invalid identity".into(),
        };
    }
    let _ = kind;
    PreflightResult {
        ok: true,
        reason: "ok".into(),
    }
}

/// Fake apply: can report API success without observable effect.
pub fn apply_native_fake(
    kind: ActuatorKind,
    api_ok: bool,
    observed_policy: &str,
    expected_policy: &str,
) -> NativeResult {
    let matches = observed_policy == expected_policy;
    let error = if !api_ok {
        Some(classify("permission denied", "apply", actuator_name(kind)))
    } else if !matches {
        let mut e = classify(
            "postcondition not background",
            "verify",
            actuator_name(kind),
        );
        e.class = ErrorClass::PostconditionFailed;
        Some(e)
    } else {
        None
    };
    NativeResult {
        api_ok,
        effect: EffectState {
            observed: observed_policy.into(),
            matches_postcondition: matches,
        },
        error,
    }
}

pub fn inspect_effect(kind: ActuatorKind, observed_policy: &str) -> EffectState {
    let expected = match kind {
        ActuatorKind::Boost => "foreground",
        ActuatorKind::ChromiumEcore => "background",
    };
    EffectState {
        observed: observed_policy.into(),
        matches_postcondition: observed_policy == expected,
    }
}

fn actuator_name(kind: ActuatorKind) -> &'static str {
    match kind {
        ActuatorKind::Boost => "boost",
        ActuatorKind::ChromiumEcore => "chromium_ecore",
    }
}

#[derive(Debug, Clone)]
pub struct ActuatorContract {
    pub kind: ActuatorKind,
    pub api: &'static str,
    pub privilege: &'static str,
    pub postcondition: &'static str,
    pub idempotent: bool,
    pub restorable: bool,
}

pub fn contracts() -> Vec<ActuatorContract> {
    vec![
        ActuatorContract {
            kind: ActuatorKind::Boost,
            api: "task_policy_set+setpriority",
            privilege: "root",
            postcondition: "foreground|nice=-10",
            idempotent: true,
            restorable: true,
        },
        ActuatorContract {
            kind: ActuatorKind::ChromiumEcore,
            api: "task_policy_set Background",
            privilege: "root",
            postcondition: "mach_policy==Background",
            idempotent: true,
            restorable: true,
        },
    ]
}

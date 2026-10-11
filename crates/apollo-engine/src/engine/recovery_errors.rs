//! Native error classification and retry policy (plan C07).

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ErrorClass {
    Unsupported,
    PermissionDenied,
    ProcessGone,
    IdentityChanged,
    StaleContext,
    Timeout,
    Conflict,
    PostconditionFailed,
    Uncertain,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExecutionError {
    pub class: ErrorClass,
    pub native_domain: String,
    pub native_code: String,
    pub stage: String,
    pub capability: String,
    pub diagnostic: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetryDecision {
    DoNotRetry,
    RetryAfterMs(u64),
    Reconcile,
    SuppressCapability,
}

pub fn classify(native_error: &str, stage: &str, capability: &str) -> ExecutionError {
    let lower = native_error.to_ascii_lowercase();
    let (class, code) = if lower.contains("permission") || lower.contains("eperm") {
        (ErrorClass::PermissionDenied, "EPERM")
    } else if lower.contains("esrch")
        || lower.contains("process gone")
        || lower.contains("no such process")
    {
        (ErrorClass::ProcessGone, "ESRCH")
    } else if lower.contains("identity") || lower.contains("pid recycled") {
        (ErrorClass::IdentityChanged, "IDENTITY")
    } else if lower.contains("stale") {
        (ErrorClass::StaleContext, "STALE")
    } else if lower.contains("timeout") || lower.contains("etimedout") {
        (ErrorClass::Timeout, "ETIMEDOUT")
    } else if lower.contains("conflict") {
        (ErrorClass::Conflict, "CONFLICT")
    } else if lower.contains("postcondition") || lower.contains("not background") {
        (ErrorClass::PostconditionFailed, "POSTCOND")
    } else if lower.contains("unsupported") || lower.contains("enotsup") {
        (ErrorClass::Unsupported, "ENOTSUP")
    } else if lower.contains("uncertain") || lower.contains("unknown ack") {
        (ErrorClass::Uncertain, "UNCERTAIN")
    } else {
        (ErrorClass::Unknown, "UNKNOWN")
    };

    ExecutionError {
        class,
        native_domain: "mach_or_posix".into(),
        native_code: code.into(),
        stage: stage.into(),
        capability: capability.into(),
        diagnostic: native_error.chars().take(200).collect(),
    }
}

pub fn retry_policy(
    error: &ExecutionError,
    attempt: u32,
    deadline_remaining_ms: u64,
) -> RetryDecision {
    match error.class {
        ErrorClass::Unsupported
        | ErrorClass::PermissionDenied
        | ErrorClass::ProcessGone
        | ErrorClass::IdentityChanged
        | ErrorClass::StaleContext
        | ErrorClass::Conflict
        | ErrorClass::PostconditionFailed => RetryDecision::DoNotRetry,
        ErrorClass::Timeout => {
            if attempt >= 3 || deadline_remaining_ms < 50 {
                RetryDecision::DoNotRetry
            } else {
                RetryDecision::RetryAfterMs(25 * (attempt as u64 + 1))
            }
        }
        ErrorClass::Uncertain => RetryDecision::Reconcile,
        ErrorClass::Unknown => RetryDecision::SuppressCapability,
    }
}

/// Chromium e-core failure strings observed in C00 inventory (BlockReason Debug → other/unk).
pub fn classify_chromium_ecore_detail(detail: &str) -> ExecutionError {
    let mut err = classify(detail, "apply", "chromium_ecore");
    // Preserve original text; if classifier fell to Unknown, keep it Unknown (don't fake success).
    if err.class == ErrorClass::Unknown {
        err.diagnostic = format!("chromium_ecore:{detail}");
    }
    err
}

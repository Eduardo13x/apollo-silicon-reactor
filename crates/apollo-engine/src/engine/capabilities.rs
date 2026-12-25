use crate::engine::types::CapabilityReport;

use crate::engine::platform::{MacOsPlatformAdapter, PlatformAdapter};

/// Runtime-reprobeable capability graph. Callers that need lifecycle-aware
/// revisions should retain the adapter; this convenience function is a fresh
/// passive snapshot and never performs write probes.
pub fn detect_capability_graph() -> crate::engine::capability_graph::CapabilityGraph {
    MacOsPlatformAdapter::detect().probe()
}

pub fn detect_capabilities() -> CapabilityReport {
    detect_capability_graph().legacy_report()
}

/// Detect capabilities for `doctor` without issuing a kernel write.
///
/// A memorystatus rewrite or `task_for_pid` acquisition is an effect. Doctor
/// has no consumed durable saga permit, so the probes stay skipped. Normal
/// action dispatch only needs the passive capability flags.
pub fn detect_capabilities_with_write_probes() -> CapabilityReport {
    let mut report = detect_capabilities();
    report.memorystatus_probe = Some("skipped: durable saga authorization required".to_string());
    report.task_for_pid_probe = Some("skipped: durable saga authorization required".to_string());
    report
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detect_capabilities_does_not_panic() {
        let _cap = detect_capabilities();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn can_taskpolicy_is_true_on_macos() {
        let cap = detect_capabilities();
        assert!(cap.can_taskpolicy, "can_taskpolicy should be true on macOS");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn can_sysctl_is_true_on_macos() {
        let cap = detect_capabilities();
        assert!(cap.can_sysctl, "can_sysctl should be true on macOS");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn unavailable_does_not_contain_taskpolicy_on_macos() {
        let cap = detect_capabilities();
        assert!(
            !cap.unavailable.contains(&"taskpolicy".to_string()),
            "unavailable should not contain 'taskpolicy' on macOS, got: {:?}",
            cap.unavailable
        );
    }

    #[test]
    fn capability_report_fields_are_bool() {
        let cap = detect_capabilities();
        // Implicit type check: these are all bool fields used in assertions
        let _ = cap.can_taskpolicy as u8;
        let _ = cap.can_sysctl as u8;
        let _ = cap.can_memorystatus as u8;
        let _ = cap.can_memory_pressure_send as u8;
        let _ = cap.can_mdutil as u8;
        let _ = cap.can_tmutil as u8;
        let _ = cap.is_root as u8;
    }

    #[test]
    fn passive_detection_never_runs_write_probes() {
        let cap = detect_capabilities();
        assert!(cap.memorystatus_probe.is_none());
        assert!(cap.task_for_pid_probe.is_none());
    }

    #[test]
    fn doctor_write_probes_stay_skipped_without_saga_authorization() {
        let cap = detect_capabilities_with_write_probes();
        assert_eq!(
            cap.memorystatus_probe.as_deref(),
            Some("skipped: durable saga authorization required")
        );
        assert_eq!(
            cap.task_for_pid_probe.as_deref(),
            Some("skipped: durable saga authorization required")
        );
        let production = include_str!("capabilities.rs")
            .split("mod tests {")
            .next()
            .expect("capabilities production source");
        assert!(
            !production.contains("probe_write") && !production.contains("task_for_pid("),
            "doctor capability detection must not write memorystatus or acquire a task port"
        );
    }
}

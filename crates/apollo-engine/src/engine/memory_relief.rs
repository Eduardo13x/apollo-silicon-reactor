//! Which memory-relief mechanism this host actually offers.
//!
//! Apollo's per-process relief action was implemented as a single sysctl write
//! to `kern.memorystatus_vm_pressure_send`. That OID does not exist on
//! macOS 26, so `can_memory_pressure_send` is false and the action was
//! discarded at its producer on every cycle at every pressure — a whole class
//! of relief silently unavailable, reported as zero rather than as absent.
//!
//! The daemon already holds working alternatives. This module names them and
//! picks one, so the daemon degrades by *mechanism* rather than by feature and
//! survives the next OS release the same way.
//!
//! Pure: selection performs no syscall. The chosen mechanism is executed by
//! `execute_actions`, behind the same safety mediation as before.

use crate::engine::types::CapabilityReport;

/// Ways to ask one process to give memory back, worst-case ordered by how
/// faithfully they reproduce the original intent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReliefMechanism {
    /// `kern.memorystatus_vm_pressure_send`. Removed in macOS 26.
    PressureSendSysctl,
    /// A non-fatal `memorystatus_control` inactive limit below current RSS.
    /// The kernel then sends the process a real memory-pressure notification,
    /// prompting it to drop caches without terminating it. This is the closest
    /// living equivalent of the sysctl, and the daemon already uses it.
    WarnLimit,
    /// Purge the process's own purgeable regions. Narrower — it only reclaims
    /// memory the process already marked discardable — but it needs nothing
    /// beyond `task_for_pid`.
    PurgeableRegions,
}

impl ReliefMechanism {
    /// Whether applying this leaves kernel state behind that someone must
    /// later clear.
    ///
    /// This is a safety property, not a detail. A warn limit that is set and
    /// never cleared leaves the process pressured indefinitely — the kind of
    /// lasting unattended side effect the daemon is required not to produce.
    /// `daemon_warn_limits` may use it because it owns an expiry; the executor
    /// path has no such lifecycle and must not.
    pub fn leaves_persistent_state(self) -> bool {
        matches!(self, Self::WarnLimit)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::PressureSendSysctl => "pressure-send-sysctl",
            Self::WarnLimit => "warn-limit",
            Self::PurgeableRegions => "purgeable-regions",
        }
    }
}

/// Pick the most faithful mechanism this host supports, or `None` when it
/// supports none. `None` is a fact to be reported at the chokepoint, never a
/// reason to drop the action silently at the producer.
pub fn select_relief_mechanism(caps: &CapabilityReport) -> Option<ReliefMechanism> {
    if caps.can_memory_pressure_send {
        return Some(ReliefMechanism::PressureSendSysctl);
    }
    if caps.is_root && caps.can_memorystatus {
        return Some(ReliefMechanism::WarnLimit);
    }
    if task_for_pid_usable(caps) {
        return Some(ReliefMechanism::PurgeableRegions);
    }
    None
}

/// The same choice, restricted to mechanisms that clean up after themselves.
///
/// Callers that cannot guarantee a later revert must use this. On macOS 26 it
/// resolves to `PurgeableRegions`, which only reclaims memory the target
/// process already marked discardable and leaves nothing to undo.
pub fn select_self_contained_relief(caps: &CapabilityReport) -> Option<ReliefMechanism> {
    // Global pressure-send is self-contained in a cleanup sense, but it is
    // not target-contained: the kernel may reclaim well beyond this PID. It
    // now requires ContinuityGuardian purge authority and therefore cannot be
    // selected by a per-process RootAction.
    task_for_pid_usable(caps).then_some(ReliefMechanism::PurgeableRegions)
}

/// `task_for_pid` fails for ad-hoc-signed binaries even as root, so a live
/// probe outranks any inference. The daemon's hot path builds its capability
/// report without write probes, though, so an absent probe falls back to the
/// privilege that makes the call plausible — and the executor still reports
/// `Applied` only on a confirmed effect.
fn task_for_pid_usable(caps: &CapabilityReport) -> bool {
    match caps.task_for_pid_probe.as_deref() {
        Some("ok") => true,
        Some(_) => false,
        None => caps.is_root,
    }
}

/// Floor for a warn limit, in MiB. Below this the limit stops describing the
/// process and starts describing the constant.
pub const MIN_WARN_LIMIT_MB: i32 = 32;

/// The inactive limit to set so the kernel notifies a process that is already
/// over it — 80% of current RSS, or 60% under Rosetta, whose JIT working set
/// is larger for the same useful footprint.
///
/// Extracted from `daemon_warn_limits`, which computed it inline. Both callers
/// now share one definition, and the seam is covered by a test rather than by
/// two copies agreeing.
pub fn warn_limit_mb(rss_bytes: u64, is_translated: bool) -> i32 {
    let ratio = if is_translated { 3u64 } else { 4u64 };
    let mb = rss_bytes.saturating_mul(ratio) / 5 / (1024 * 1024);
    i32::try_from(mb).unwrap_or(i32::MAX).max(MIN_WARN_LIMIT_MB)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn caps() -> CapabilityReport {
        CapabilityReport {
            can_taskpolicy: true,
            can_sysctl: true,
            can_memorystatus: true,
            can_memory_pressure_send: false,
            can_mdutil: true,
            can_tmutil: true,
            is_root: true,
            p_core_count: Some(4),
            e_core_count: Some(6),
            unavailable: Vec::new(),
            memorystatus_probe: None,
            task_for_pid_probe: None,
        }
    }

    /// The host this campaign started on: root, memorystatus available, the
    /// legacy sysctl gone. Before this module that combination produced no
    /// relief at all.
    #[test]
    fn macos_26_root_falls_through_to_the_warn_limit() {
        assert_eq!(
            select_relief_mechanism(&caps()),
            Some(ReliefMechanism::WarnLimit)
        );
    }

    #[test]
    fn a_host_that_still_has_the_sysctl_keeps_using_it() {
        let mut c = caps();
        c.can_memory_pressure_send = true;
        assert_eq!(
            select_relief_mechanism(&c),
            Some(ReliefMechanism::PressureSendSysctl)
        );
    }

    #[test]
    fn without_root_the_lever_falls_back_to_what_task_for_pid_allows() {
        let mut c = caps();
        c.is_root = false;
        assert_eq!(select_relief_mechanism(&c), None, "no probe, no fallback");
        c.task_for_pid_probe = Some("fail: not permitted".to_string());
        assert_eq!(
            select_relief_mechanism(&c),
            None,
            "a failed probe is not a mechanism"
        );
        c.task_for_pid_probe = Some("ok".to_string());
        assert_eq!(
            select_relief_mechanism(&c),
            Some(ReliefMechanism::PurgeableRegions)
        );
    }

    /// Absence must be reportable. A host with nothing available yields None
    /// so the chokepoint can name the block instead of counting a zero.
    #[test]
    fn a_host_with_no_mechanism_says_so() {
        let mut c = caps();
        c.is_root = false;
        c.can_memorystatus = false;
        c.task_for_pid_probe = Some("fail: (os/kern) failure".to_string());
        assert_eq!(select_relief_mechanism(&c), None);
        assert_eq!(select_self_contained_relief(&c), None);
    }

    /// The executor has no revert lifecycle for this action, so it must not be
    /// handed a mechanism that leaves state behind.
    #[test]
    fn the_self_contained_choice_never_leaves_state_to_clear() {
        // macOS 26 root: the faithful pick is a warn limit, which persists.
        let c = caps();
        assert_eq!(
            select_relief_mechanism(&c),
            Some(ReliefMechanism::WarnLimit)
        );
        assert!(ReliefMechanism::WarnLimit.leaves_persistent_state());
        assert_eq!(
            select_self_contained_relief(&c),
            Some(ReliefMechanism::PurgeableRegions),
            "the executor gets the mechanism it can afford to apply unattended"
        );
        assert!(!ReliefMechanism::PurgeableRegions.leaves_persistent_state());
        assert!(!ReliefMechanism::PressureSendSysctl.leaves_persistent_state());
    }

    #[test]
    fn pressure_send_never_hides_inside_a_per_process_action() {
        let mut c = caps();
        c.can_memory_pressure_send = true;
        assert_eq!(
            select_self_contained_relief(&c),
            Some(ReliefMechanism::PurgeableRegions)
        );
    }

    /// The daemon's hot path builds capabilities without write probes, so an
    /// absent probe must not silently disable the only living mechanism.
    #[test]
    fn an_absent_probe_falls_back_to_privilege_not_to_nothing() {
        let mut c = caps();
        c.task_for_pid_probe = None;
        assert_eq!(
            select_self_contained_relief(&c),
            Some(ReliefMechanism::PurgeableRegions)
        );
        c.is_root = false;
        assert_eq!(select_self_contained_relief(&c), None);
    }

    #[test]
    fn the_warn_limit_sits_below_current_rss_and_never_under_the_floor() {
        let mb = 1024 * 1024;
        assert_eq!(warn_limit_mb(500 * mb, false), 400, "80% of 500 MiB");
        assert_eq!(warn_limit_mb(500 * mb, true), 300, "60% under Rosetta");
        assert_eq!(
            warn_limit_mb(1 * mb, false),
            MIN_WARN_LIMIT_MB,
            "a tiny process still gets a floor, not a zero"
        );
        assert_eq!(warn_limit_mb(0, false), MIN_WARN_LIMIT_MB);
        assert!(
            warn_limit_mb(u64::MAX, false) > 0,
            "an absurd RSS must not wrap into a negative limit"
        );
    }
}

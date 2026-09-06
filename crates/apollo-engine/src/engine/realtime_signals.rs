//! Realtime user-activity signals beyond the CoreAudio full-duplex probe.
//!
//! B.2 (2026-06-09 prod incident follow-up): the Meet-call guard landed in
//! `257baea` keyed exclusively on `coreaudio_active::is_realtime_call_active`
//! (default-output AND default-input both running). That misses the
//! *screen-share* leg of a call: post-screen-share traffic whipsaw showed
//! "high retransmissions scaling UP" immediately followed by "low
//! retransmissions -25% scale-down". Screen capture on macOS is mediated by
//! a small set of system processes (`replayd`, `screencaptureui`,
//! `ScreenSharingAgent`) — their presence is a cheap, reliable proxy for an
//! active capture session.
//!
//! The proc-table scan costs ~2-4ms over ~600 pids, which is too expensive
//! to pay every daemon cycle inside the 100ms p95 budget. `ScreenCaptureCache`
//! amortises it behind a 6s TTL — capture sessions last minutes, so a 6s
//! staleness window is harmless while cutting the scan to ~once per 6s.

use std::time::{Duration, Instant};

use crate::engine::proc_taskinfo::{get_proc_path, get_rusage_info, list_all_pids};

#[cfg(target_os = "macos")]
#[link(name = "Carbon", kind = "framework")]
extern "C" {
    fn IsSecureEventInputEnabled() -> u8;
}

/// Public macOS signal used to keep mutable experiments away from password
/// entry. `None` means the platform cannot establish the state, so callers can
/// fail closed without pretending Secure Input is inactive.
pub fn secure_event_input_state() -> Option<bool> {
    #[cfg(target_os = "macos")]
    {
        // SAFETY: this is a parameterless, process-global query exported by the
        // public CarbonEvents API since macOS 10.3.
        Some(unsafe { IsSecureEventInputEnabled() != 0 })
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

/// How long a scan result stays valid before the proc table is re-scanned.
/// 6s balances detection latency (screen shares last minutes) against the
/// ~2-4ms scan cost on the daemon hot path (p95 budget 100ms).
const SCREEN_CAPTURE_TTL: Duration = Duration::from_secs(6);

/// Executable-path suffixes that indicate an active screen-capture session.
/// Matched against the *full* proc_pidpath so a user binary named e.g.
/// `myreplayd-tool` cannot spoof the gate — the path must end with the
/// exact `/name` component.
fn is_strong_screen_capture_path(path: &str) -> bool {
    path.ends_with("/screencaptureui") || path.ends_with("/ScreenSharingAgent")
}

fn is_replayd_path(path: &str) -> bool {
    path.ends_with("/replayd")
}

#[derive(Debug, Clone, Copy)]
struct ReplaydSample {
    pid: u32,
    proc_start_abstime: u64,
    cpu_ns: u64,
    io_bytes: u64,
    sampled_at: Instant,
}

impl ReplaydSample {
    fn read(pid: u32) -> Option<Self> {
        let usage = get_rusage_info(pid)?;
        Some(Self {
            pid,
            proc_start_abstime: usage.proc_start_abstime,
            cpu_ns: usage.on_cpu_ns(),
            io_bytes: usage.disk_read_bytes.saturating_add(usage.disk_write_bytes),
            sampled_at: Instant::now(),
        })
    }
}

fn replayd_is_actively_capturing(previous: ReplaydSample, current: ReplaydSample) -> bool {
    if previous.pid != current.pid || previous.proc_start_abstime != current.proc_start_abstime {
        return false;
    }
    let elapsed_ns = current
        .sampled_at
        .saturating_duration_since(previous.sampled_at)
        .as_nanos() as u64;
    if elapsed_ns == 0 {
        return false;
    }

    // A resident replayd is normal on modern macOS. Require measurable work:
    // at least 0.5% of one core, or sustained 64 KiB/s of I/O, over the TTL.
    let cpu_delta = current.cpu_ns.saturating_sub(previous.cpu_ns);
    let io_delta = current.io_bytes.saturating_sub(previous.io_bytes);
    cpu_delta.saturating_mul(200) >= elapsed_ns
        || io_delta.saturating_mul(1_000_000_000) >= elapsed_ns.saturating_mul(64 * 1024)
}

/// TTL-cached detector for active screen capture (replayd et al.).
///
/// Lives as per-loop `mut` state in the daemon (same pattern as
/// `last_netstat_tick`); NOT a global — the cache is single-consumer.
#[derive(Debug)]
pub struct ScreenCaptureCache {
    last_check: Option<Instant>,
    cached: bool,
    replayd_sample: Option<ReplaydSample>,
}

impl Default for ScreenCaptureCache {
    fn default() -> Self {
        Self::new()
    }
}

impl ScreenCaptureCache {
    pub fn new() -> Self {
        Self {
            last_check: None,
            cached: false,
            replayd_sample: None,
        }
    }

    /// Returns true when a screen-capture process is running.
    ///
    /// Re-scans the proc table at most once per `SCREEN_CAPTURE_TTL`;
    /// otherwise returns the cached verdict. The scan early-returns on the
    /// first matching pid.
    pub fn check(&mut self) -> bool {
        if let Some(at) = self.last_check {
            if at.elapsed() < SCREEN_CAPTURE_TTL {
                return self.cached;
            }
        }
        let scan = scan_for_screen_capture();
        self.cached = scan.strong_capture
            || scan
                .replayd
                .zip(self.replayd_sample)
                .is_some_and(|(current, previous)| {
                    replayd_is_actively_capturing(previous, current)
                });
        self.replayd_sample = scan.replayd;
        self.last_check = Some(Instant::now());
        self.cached
    }
}

#[derive(Default)]
struct CaptureScan {
    strong_capture: bool,
    replayd: Option<ReplaydSample>,
}

/// One full proc-table pass: ~2-4ms over ~600 pids. A resident `replayd`
/// alone is not a capture signal; its activity is compared across scans.
fn scan_for_screen_capture() -> CaptureScan {
    let mut scan = CaptureScan::default();
    for pid in list_all_pids() {
        if let Some(path) = get_proc_path(pid) {
            if is_strong_screen_capture_path(&path) {
                scan.strong_capture = true;
                break;
            }
            if scan.replayd.is_none() && is_replayd_path(&path) {
                scan.replayd = ReplaydSample::read(pid);
            }
        }
    }
    scan
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn screen_capture_path_matches_exact_suffixes() {
        assert!(is_replayd_path("/usr/libexec/replayd"));
        assert!(is_strong_screen_capture_path(
            "/System/Library/CoreServices/screencaptureui"
        ));
        assert!(is_strong_screen_capture_path(
            "/System/Library/CoreServices/RemoteManagement/ScreenSharingAgent"
        ));
    }

    #[test]
    fn screen_capture_path_rejects_lookalikes_and_substrings() {
        // Suffix match must require the exact `/name` component.
        assert!(!is_replayd_path("/usr/local/bin/myreplayd-tool"));
        assert!(!is_replayd_path("/usr/local/bin/notreplayd"));
        assert!(!is_replayd_path("/usr/libexec/replayd/helper"));
        assert!(!is_strong_screen_capture_path(""));
        assert!(!is_strong_screen_capture_path("/usr/sbin/cfprefsd"));
    }

    #[test]
    fn check_does_not_panic_and_returns_bool() {
        // Live proc-table scan on the test machine — outcome is environment
        // dependent (replayd may or may not be running); we only assert the
        // scan completes and the cache records the verdict.
        let mut cache = ScreenCaptureCache::new();
        let first = cache.check();
        assert!(cache.last_check.is_some());
        assert_eq!(cache.cached, first);
    }

    #[test]
    fn secure_event_input_probe_is_available_on_macos() {
        #[cfg(target_os = "macos")]
        assert!(secure_event_input_state().is_some());
        #[cfg(not(target_os = "macos"))]
        assert_eq!(secure_event_input_state(), None);
    }

    #[test]
    fn ttl_cache_returns_cached_value_within_window() {
        // Force a cached verdict that almost certainly disagrees with a live
        // scan in CI (cached=true) — a fresh TTL must short-circuit the scan
        // and echo the cached value back.
        let mut cache = ScreenCaptureCache {
            last_check: Some(Instant::now()),
            cached: true,
            replayd_sample: None,
        };
        assert!(cache.check(), "fresh TTL must return cached value");

        // Same shape with cached=false to prove the short-circuit isn't a
        // constant-true accident.
        let mut cache = ScreenCaptureCache {
            last_check: Some(Instant::now()),
            cached: false,
            replayd_sample: None,
        };
        assert!(!cache.check(), "fresh TTL must return cached value");
    }

    #[test]
    fn ttl_cache_rescans_after_window_expires() {
        let stale = Instant::now() - SCREEN_CAPTURE_TTL - Duration::from_secs(1);
        let mut cache = ScreenCaptureCache {
            last_check: Some(stale),
            cached: true,
            replayd_sample: None,
        };
        let _ = cache.check();
        // The rescan must refresh the timestamp regardless of verdict.
        assert!(
            cache.last_check.expect("timestamp refreshed").elapsed() < Duration::from_secs(2),
            "expired TTL must trigger a rescan and refresh last_check"
        );
    }

    #[test]
    fn idle_replayd_does_not_count_as_screen_capture() {
        let previous = ReplaydSample {
            pid: 42,
            proc_start_abstime: 7,
            cpu_ns: 1_000_000,
            io_bytes: 4096,
            sampled_at: Instant::now() - Duration::from_secs(6),
        };
        let current = ReplaydSample {
            sampled_at: Instant::now(),
            ..previous
        };
        assert!(!replayd_is_actively_capturing(previous, current));
    }

    #[test]
    fn active_replayd_counts_as_screen_capture() {
        let previous = ReplaydSample {
            pid: 42,
            proc_start_abstime: 7,
            cpu_ns: 1_000_000,
            io_bytes: 4096,
            sampled_at: Instant::now() - Duration::from_secs(6),
        };
        let current = ReplaydSample {
            cpu_ns: previous.cpu_ns + 60_000_000,
            sampled_at: Instant::now(),
            ..previous
        };
        assert!(replayd_is_actively_capturing(previous, current));
    }
}

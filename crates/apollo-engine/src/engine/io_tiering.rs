//! Granular I/O Traffic Shaping — foreground-aware disk bandwidth allocation.
//!
//! macOS exposes 5 I/O priority levels via `taskpolicy -d` and direct
//! `setiopolicy_np()` syscalls.  This module dynamically shapes I/O
//! bandwidth: the foreground app gets full SSD throughput while background
//! processes are throttled proportionally to their priority.
//!
//! # Evidence
//!
//! - **Iyer & Druschel 2001**, "Anticipatory Scheduling: A Disk Scheduling
//!   Framework to Overcome Deceptive Idleness in Synchronous I/O", SOSP:
//!   Demonstrated that anticipatory scheduling + I/O priority classes reduce
//!   foreground I/O latency by 50-70% under concurrent background load.
//!
//! - **Pratt & Waterman 2004**, "Completely Fair I/O Scheduling Framework",
//!   Linux CFQ: Per-process I/O priorities with foreground boost eliminate
//!   starvation while maintaining background throughput.
//!
//! - **Apple `setiopolicy_np(2)`**: Direct process-level I/O policy syscall.
//!   Scope `IOPOL_SCOPE_PROCESS` + type `IOPOL_TYPE_DISK` with policy values
//!   Normal/Passive/Throttle/Utility/Standard.  ~50µs vs ~5ms for taskpolicy CLI.
//!
//! # I/O Shaper
//!
//! `IoShaper` tracks foreground PID and applies policies reactively:
//! - Foreground app + children → Interactive (tier 0)
//! - Recently visible apps → Standard (tier 1)
//! - System daemons → Utility (tier 2)
//! - Silent background → Throttle (tier 3)
//! - Stale/telemetry → Passive (tier 4)
//!
//! Under memory pressure, all non-foreground I/O is demoted by 1 tier.

use std::collections::HashMap;
use std::time::Instant;

use crate::engine::process_classifier::ProcessTier;

// ── setiopolicy_np FFI ──────────────────────────────────────────────────────

/// I/O policy constants from <sys/resource.h>.
#[cfg(target_os = "macos")]
mod iopol {
    #![allow(dead_code)]
    pub const IOPOL_TYPE_DISK: libc::c_int = 0;
    pub const IOPOL_SCOPE_PROCESS: libc::c_int = 0;

    // Policy values (higher = more throttled)
    pub const IOPOL_DEFAULT: libc::c_int = 0;
    pub const IOPOL_STANDARD: libc::c_int = 5;
    pub const IOPOL_UTILITY: libc::c_int = 4;
    pub const IOPOL_THROTTLE: libc::c_int = 2;
    pub const IOPOL_PASSIVE: libc::c_int = 3;

    extern "C" {
        /// Set I/O policy for a process.
        /// `setiopolicy_np(type, scope, policy)` — applies to the calling process.
        /// For other processes, we need task_for_pid → task_policy_set (handled by MachQoS).
        pub fn setiopolicy_np(
            iotype: libc::c_int,
            scope: libc::c_int,
            policy: libc::c_int,
        ) -> libc::c_int;
    }
}

/// Darwin disk I/O priority tiers (mapped to `taskpolicy -d <N>`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IOTier {
    /// Foreground interactive: swap paging, active compilation.
    Interactive = 0,
    /// Background visible: apps open but not focused.
    Standard = 1,
    /// Indexing tier: Spotlight, Time Machine, FSEvents.
    Utility = 2,
    /// Throttled: silent daemons, telemetry.
    Throttle = 3,
    /// Passive: completely deferrable, only when SSD is idle.
    Passive = 4,
}

impl IOTier {
    /// Demote by one tier (for pressure-aware escalation).
    fn demote(self) -> Self {
        match self {
            IOTier::Interactive => IOTier::Standard,
            IOTier::Standard => IOTier::Utility,
            IOTier::Utility => IOTier::Throttle,
            IOTier::Throttle => IOTier::Passive,
            IOTier::Passive => IOTier::Passive,
        }
    }
}

/// Map a process classifier tier to the appropriate I/O priority.
pub fn io_tier_for_process(tier: ProcessTier) -> IOTier {
    match tier {
        ProcessTier::ActiveForeground => IOTier::Interactive,
        ProcessTier::SystemEssential => IOTier::Interactive,
        ProcessTier::BackgroundVisible => IOTier::Standard,
        ProcessTier::AppHelper => IOTier::Standard,
        ProcessTier::SilentDaemon => IOTier::Utility,
        ProcessTier::Stale => IOTier::Passive,
        ProcessTier::ZombieOrphan => IOTier::Passive,
        ProcessTier::Telemetry => IOTier::Throttle,
    }
}

/// Map throttle aggressiveness to an I/O tier.
/// What a throttle of a given aggressiveness actually changes.
///
/// A non-aggressive throttle used to ask `set_tier` for `Normal`, and
/// `set_latency_and_throughput` for `Default`/`Default`. Nearly every process
/// on the machine is already exactly that, so the manager reported `NoOp`,
/// nothing moved, and `action_applied` stayed false - which the journal wrote
/// down as a failed throttle. Combined with `setpriority` having its arguments
/// transposed until 2026-09-06, both paths were dead at once and the record
/// reads 0 successes against 1,535 attempts over a month.
///
/// The CPU half was never the point of a gentle throttle. The comment beside
/// it said so - "scheduler decides, less invasive than E-cores-only" - which
/// describes deprioritising I/O and leaving scheduling alone. This says that
/// in the type instead of in a comment, so the syscall is not issued and the
/// outcome is not mistaken for a failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThrottlePlan {
    /// `None` when scheduling is deliberately left to the kernel.
    pub cpu_tier: Option<ThrottleCpuTier>,
    pub io_tier: IOTier,
}

/// The scheduling tier a throttle may ask for. Mirrors `mach_qos::SchedulingTier`
/// without this module depending on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThrottleCpuTier {
    /// E-cores only.
    Background,
}

pub fn throttle_plan(aggressive: bool) -> ThrottlePlan {
    if aggressive {
        ThrottlePlan {
            cpu_tier: Some(ThrottleCpuTier::Background),
            io_tier: IOTier::Passive,
        }
    } else {
        // I/O only. Asking for `Normal` would be asking a process to stay as
        // it is, and there is no tier between Normal and Background to ask for.
        ThrottlePlan {
            cpu_tier: None,
            io_tier: IOTier::Throttle,
        }
    }
}

/// Darwin background scheduling tier constant (sys/resource.h).
/// `setpriority(PRIO_DARWIN_BG, pid, 1)` puts a process into background
/// scheduling class — lower CPU + IO priority, but **turnstile-compatible**:
/// the kernel can temporarily override it for priority inheritance when a
/// higher-priority thread blocks on an IPC from a background process.
/// Unlike `setpriority(PRIO_PROCESS, pid, 20)` (nice=20), this does NOT
/// create a hard scheduling floor that breaks the turnstile chain.
/// Darwin's background-QoS *priority value*, from `<sys/resource.h>`. It goes
/// in `setpriority`'s third argument, never the first: the first selects
/// *which* entity is addressed, and 0x1000 is not one of those. Passing it
/// there returned EINVAL for every process, including the caller's own, which
/// is why no throttle Apollo ever issued mutated anything.
#[cfg(target_os = "macos")]
const PRIO_DARWIN_BG: libc::c_int = 0x1000;
/// The `which` selector that addresses a whole process, from the same header.
#[cfg(target_os = "macos")]
const PRIO_DARWIN_PROCESS: libc::c_int = 4;

/// Apply an I/O tier to a process via `PRIO_DARWIN_BG`.
/// Best-effort: returns false on failure but does not panic.
///
/// Uses `PRIO_DARWIN_BG` (Darwin background QoS) instead of
/// `PRIO_PROCESS + nice=20`. The distinction matters for system stability:
/// nice=20 permanently degrades CPU scheduling and breaks the Mach turnstile
/// priority-inheritance chain. Darwin background QoS is overrideable by the
/// kernel when a higher-priority thread (e.g. WindowServer, Finder) blocks
/// on an IPC from a backgrounded process.
pub fn apply_io_tier(pid: u32, tier: IOTier) -> bool {
    #[cfg(target_os = "macos")]
    match tier {
        IOTier::Interactive | IOTier::Standard => {
            // Remove Darwin background status — restore normal scheduling.
            unsafe { libc::setpriority(PRIO_DARWIN_PROCESS, pid, 0) == 0 }
        }
        IOTier::Utility | IOTier::Throttle | IOTier::Passive => {
            // Set Darwin background (turnstile-compatible background QoS).
            unsafe { libc::setpriority(PRIO_DARWIN_PROCESS, pid, PRIO_DARWIN_BG) == 0 }
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (pid, tier);
        false
    }
}

/// Apply an I/O tier via direct Mach syscall through MachQoSManager.
/// Falls back to CLI `taskpolicy -d` when the direct path fails.
pub fn apply_io_tier_direct(
    pid: u32,
    tier: IOTier,
    qos_mgr: Option<&mut crate::engine::mach_qos::MachQoSManager>,
) -> bool {
    if let Some(mgr) = qos_mgr {
        let io_val = tier as i32;
        if mgr.set_io_tier(pid, io_val) {
            return true;
        }
    }
    // Fallback to CLI.
    apply_io_tier(pid, tier)
}

// ── I/O Traffic Shaper ──────────────────────────────────────────────────────

/// Minimum interval between re-applying I/O policy to the same PID.
/// Avoids syscall spam when nothing changed.
const MIN_REAPPLY_SECS: u64 = 60;

/// Maximum tracked PIDs (prevent unbounded growth).
/// Must exceed the typical live-process count (500-600 on macOS) to avoid
/// cache thrashing: when this is too small, entries are evicted and
/// re-applied every run, causing hundreds of unnecessary task_for_pid syscalls.
const MAX_TRACKED_PIDS: usize = 800;

/// Tracks per-PID I/O tier assignments and applies them reactively.
pub struct IoShaper {
    /// Current tier assignment per PID.
    assignments: HashMap<u32, TierAssignment>,
    /// Stats: total tier changes applied.
    pub total_changes: u64,
    /// Stats: total demotions from pressure escalation.
    pub pressure_demotions: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IoPromotionDisposition {
    Applied,
    NoOp,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IoPromotionOutcome {
    pub pid: u32,
    pub disposition: IoPromotionDisposition,
}

struct TierAssignment {
    tier: IOTier,
    applied_at: Instant,
}

impl Default for IoShaper {
    fn default() -> Self {
        Self::new()
    }
}

impl IoShaper {
    pub fn new() -> Self {
        Self {
            assignments: HashMap::new(),
            total_changes: 0,
            pressure_demotions: 0,
        }
    }

    /// Shape I/O for a set of processes based on their classifier tier.
    ///
    /// `foreground_pids`: PIDs in the foreground family (app + children).
    /// `process_tiers`: all processes with their classifier tier.
    /// `under_pressure`: if true, demote all non-foreground by 1 tier.
    /// `qos_mgr`: optional MachQoS manager for direct syscall path.
    ///
    /// Returns the number of tier changes applied this cycle.
    pub fn shape(
        &mut self,
        foreground_pids: &[u32],
        process_tiers: &[(u32, ProcessTier)],
        under_pressure: bool,
        mut qos_mgr: Option<&mut crate::engine::mach_qos::MachQoSManager>,
    ) -> u32 {
        let now = Instant::now();
        let mut changes = 0u32;
        let fg_set: std::collections::HashSet<u32> = foreground_pids.iter().copied().collect();

        for &(pid, tier) in process_tiers {
            let mut io_tier = if fg_set.contains(&pid) {
                IOTier::Interactive
            } else {
                io_tier_for_process(tier)
            };

            // Pressure escalation: demote non-foreground by 1 tier.
            if under_pressure && !fg_set.contains(&pid) {
                io_tier = io_tier.demote();
                self.pressure_demotions += 1;
            }

            // Check if we need to apply (skip if same tier + recently applied).
            if let Some(existing) = self.assignments.get(&pid) {
                if existing.tier == io_tier
                    && now.duration_since(existing.applied_at).as_secs() < MIN_REAPPLY_SECS
                {
                    continue; // No change needed.
                }
            }

            // Apply via direct syscall (fast path) or CLI (fallback).
            // We split the borrow here to avoid borrowing self mutably twice.
            let success = if let Some(ref mut mgr) = { qos_mgr.as_deref_mut() } {
                let io_val = io_tier as i32;
                if mgr.set_io_tier(pid, io_val) {
                    true
                } else {
                    apply_io_tier(pid, io_tier)
                }
            } else {
                apply_io_tier(pid, io_tier)
            };

            if success {
                // Evict oldest if at capacity.
                if self.assignments.len() >= MAX_TRACKED_PIDS
                    && !self.assignments.contains_key(&pid)
                {
                    if let Some(&oldest_pid) = self
                        .assignments
                        .iter()
                        .min_by_key(|(_, a)| a.applied_at)
                        .map(|(k, _)| k)
                    {
                        self.assignments.remove(&oldest_pid);
                    }
                }

                self.assignments.insert(
                    pid,
                    TierAssignment {
                        tier: io_tier,
                        applied_at: now,
                    },
                );
                self.total_changes += 1;
                changes += 1;
            }
        }

        changes
    }

    /// Immediately release Apollo's Darwin-background assignment for a small
    /// foreground family. This is the conservative acceleration path for
    /// Chromium/Electron: it hands scheduling back to macOS without applying
    /// explicit task QoS, affinity, jetsam, or signals.
    pub fn promote_interactive(
        &mut self,
        pids: &[u32],
        qos_mgr: Option<&mut crate::engine::mach_qos::MachQoSManager>,
    ) -> u32 {
        self.promote_interactive_outcomes(pids, qos_mgr)
            .into_iter()
            .filter(|outcome| outcome.disposition == IoPromotionDisposition::Applied)
            .count() as u32
    }

    pub fn promote_interactive_outcomes(
        &mut self,
        pids: &[u32],
        mut qos_mgr: Option<&mut crate::engine::mach_qos::MachQoSManager>,
    ) -> Vec<IoPromotionOutcome> {
        let now = Instant::now();
        let mut outcomes = Vec::with_capacity(pids.len());
        for &pid in pids {
            // Only undo a demotion this shaper can prove it owns. Unknown
            // processes are already under macOS/RunningBoard control, so a
            // blind clear would be an unmeasurable no-op reported as success.
            if !self
                .assignments
                .get(&pid)
                .is_some_and(|existing| existing.tier != IOTier::Interactive)
            {
                outcomes.push(IoPromotionOutcome {
                    pid,
                    disposition: IoPromotionDisposition::NoOp,
                });
                continue;
            }

            let success = if let Some(ref mut manager) = { qos_mgr.as_deref_mut() } {
                manager.set_io_tier(pid, IOTier::Interactive as i32)
                    || apply_io_tier(pid, IOTier::Interactive)
            } else {
                apply_io_tier(pid, IOTier::Interactive)
            };
            if !success {
                outcomes.push(IoPromotionOutcome {
                    pid,
                    disposition: IoPromotionDisposition::Failed,
                });
                continue;
            }

            if self.assignments.len() >= MAX_TRACKED_PIDS && !self.assignments.contains_key(&pid) {
                if let Some(&oldest_pid) = self
                    .assignments
                    .iter()
                    .min_by_key(|(_, assignment)| assignment.applied_at)
                    .map(|(tracked_pid, _)| tracked_pid)
                {
                    self.assignments.remove(&oldest_pid);
                }
            }
            self.assignments.insert(
                pid,
                TierAssignment {
                    tier: IOTier::Interactive,
                    applied_at: now,
                },
            );
            self.total_changes = self.total_changes.saturating_add(1);
            outcomes.push(IoPromotionOutcome {
                pid,
                disposition: IoPromotionDisposition::Applied,
            });
        }
        outcomes
    }

    /// Clean up entries for PIDs that no longer exist.
    pub fn gc(&mut self) {
        let now = Instant::now();
        self.assignments
            .retain(|_, a| now.duration_since(a.applied_at).as_secs() < 300);
    }

    /// Number of PIDs currently tracked.
    pub fn tracked_pids(&self) -> usize {
        self.assignments.len()
    }
}

// ── Tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn io_tier_mapping() {
        assert_eq!(
            io_tier_for_process(ProcessTier::ActiveForeground),
            IOTier::Interactive
        );
        assert_eq!(
            io_tier_for_process(ProcessTier::Telemetry),
            IOTier::Throttle
        );
        assert_eq!(io_tier_for_process(ProcessTier::Stale), IOTier::Passive);
    }

    #[test]
    fn tier_demote() {
        assert_eq!(IOTier::Interactive.demote(), IOTier::Standard);
        assert_eq!(IOTier::Passive.demote(), IOTier::Passive); // floor
    }

    #[test]
    fn shaper_new() {
        let shaper = IoShaper::new();
        assert_eq!(shaper.tracked_pids(), 0);
        assert_eq!(shaper.total_changes, 0);
    }

    #[test]
    fn recent_interactive_assignment_does_not_need_reapply() {
        let mut shaper = IoShaper::new();
        shaper.assignments.insert(
            42,
            TierAssignment {
                tier: IOTier::Interactive,
                applied_at: Instant::now(),
            },
        );

        assert_eq!(shaper.promote_interactive(&[42], None), 0);
        assert_eq!(shaper.total_changes, 0);
        assert_eq!(shaper.promote_interactive(&[43], None), 0);
        assert_eq!(shaper.total_changes, 0);
    }

    #[test]
    fn interactive_promotion_reports_every_selected_pid_instead_of_only_a_count() {
        let mut shaper = IoShaper::new();

        let outcomes = shaper.promote_interactive_outcomes(&[42, 43], None);

        assert_eq!(outcomes.len(), 2);
        assert_eq!(outcomes[0].pid, 42);
        assert_eq!(outcomes[0].disposition, IoPromotionDisposition::NoOp);
        assert_eq!(outcomes[1].pid, 43);
        assert_eq!(outcomes[1].disposition, IoPromotionDisposition::NoOp);
    }

    #[test]
    fn throttle_mapping() {}

    #[test]
    fn shaper_gc() {
        let mut shaper = IoShaper::new();
        shaper.assignments.insert(
            99999,
            TierAssignment {
                tier: IOTier::Standard,
                applied_at: Instant::now(),
            },
        );
        shaper.gc();
        // Recent entry should survive GC.
        assert_eq!(shaper.tracked_pids(), 1);
    }
}

#[cfg(test)]
mod throttle_plan_tests {
    use super::*;

    /// The defect, stated as a property: a gentle throttle must not ask the
    /// kernel for the tier the process is already in. There is no tier between
    /// Normal and Background, so the honest answer is not to ask at all.
    #[test]
    fn a_gentle_throttle_changes_io_and_leaves_scheduling_alone() {
        let plan = throttle_plan(false);
        assert_eq!(
            plan.cpu_tier, None,
            "requesting Normal is requesting the status quo, and a no-op was \
             being recorded as a failed throttle"
        );
        assert_eq!(plan.io_tier, IOTier::Throttle);
    }

    #[test]
    fn an_aggressive_throttle_still_routes_to_e_cores() {
        let plan = throttle_plan(true);
        assert_eq!(plan.cpu_tier, Some(ThrottleCpuTier::Background));
        assert_eq!(plan.io_tier, IOTier::Passive);
    }

    /// Both plans must do *something*, or the action is a lie by another name.
    #[test]
    fn every_plan_deprioritises_io() {
        for aggressive in [false, true] {
            let plan = throttle_plan(aggressive);
            assert!(
                matches!(
                    plan.io_tier,
                    IOTier::Throttle | IOTier::Passive | IOTier::Utility
                ),
                "a throttle that changes nothing is not a throttle"
            );
        }
    }
}

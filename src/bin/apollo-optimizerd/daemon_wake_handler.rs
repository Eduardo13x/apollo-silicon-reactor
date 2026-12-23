//! # Daemon Wake Handler
//!
//! Per-cycle sleep/wake detection and post-wake grace window management.
//!
//! Handles native wake notifications, with a wall-clock gap as a fallback:
//! - Engages a 60s post-wake grace window (suppresses aggressive freezes)
//! - Resets volatile Kalman/OutcomeTracker state (stale from sleep)
//! - Queues all frozen PIDs for staggered SIGCONT (5/cycle drain loop)
//! - Clears turbo frozen PID set
//!
//! Staggered unfreeze avoids the 1-3GB decompression spike that a mass
//! SIGCONT produces on M1 8GB. [Nygard 2018] bulkhead pattern.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Instant;

use apollo_engine::engine::daemon_helpers::{write_wake_state, WakeRuntimeState};
use apollo_engine::engine::daemon_state::SharedState;
use apollo_engine::engine::display_turbo::DisplayTurbo;
use apollo_engine::engine::lock_ext::LockRecover;
use apollo_engine::engine::outcome_tracker::OutcomeTracker;
use apollo_engine::engine::signal_intelligence::SignalIntelligence;
use chrono::{Duration as ChronoDuration, Utc};

/// Only the first resumed tick allocates this trace. Consecutive intervals
/// partition elapsed time; nested stage counters must not be added to them.
pub(super) struct WakeProfile {
    previous: Instant,
    cpu: Option<u64>,
    spans: Vec<(&'static str, u64, Option<u64>)>,
}

fn thread_cpu_us() -> Option<u64> {
    let mut time = std::mem::MaybeUninit::<libc::timespec>::uninit();
    // SAFETY: clock_gettime initializes the timespec on success only.
    let time = unsafe {
        if libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, time.as_mut_ptr()) != 0 {
            return None;
        }
        time.assume_init()
    };
    Some(time.tv_sec as u64 * 1_000_000 + time.tv_nsec as u64 / 1_000)
}

impl WakeProfile {
    pub(super) fn start() -> Self {
        Self {
            previous: Instant::now(),
            cpu: thread_cpu_us(),
            spans: Vec::with_capacity(48),
        }
    }

    pub(super) fn mark_at(&mut self, name: &'static str, at: Instant) {
        let cpu = thread_cpu_us();
        let spent = cpu
            .zip(self.cpu)
            .and_then(|(end, start)| end.checked_sub(start));
        self.spans.push((
            name,
            at.duration_since(self.previous).as_micros() as u64,
            spent,
        ));
        self.previous = at;
        self.cpu = cpu;
    }

    pub(super) fn report(self, daemon_epoch: u64, cycle_count: u64) {
        use std::fmt::Write;
        let mut spans = String::with_capacity(768);
        for (name, elapsed, cpu) in self.spans {
            let _ = write!(spans, "{name}:{elapsed}/");
            if let Some(cpu) = cpu {
                let _ = write!(spans, "{cpu} ");
            } else {
                spans.push_str("na ");
            }
        }
        tracing::info!(target: "apollo.wake", daemon_epoch, cycle_count,
            wall_cpu_us = %spans.trim_end(), "wake stage profile");
    }
}

#[inline]
pub(super) fn mark(profile: &mut Option<WakeProfile>, name: &'static str) {
    if let Some(profile) = profile {
        profile.mark_at(name, Instant::now());
    }
}

#[derive(Default)]
struct WakeMailbox {
    pending: Option<WakeRuntimeState>,
    closed: bool,
}

/// A best-effort checkpoint, separate from in-memory grace and recovery WALs.
pub(super) struct WakeStateWriter(Arc<(Mutex<WakeMailbox>, Condvar)>);

impl WakeStateWriter {
    pub fn spawn(path: PathBuf) -> Option<Self> {
        match Self::with_sink(move |state| write_wake_state(&path, &state)) {
            Ok(writer) => Some(writer),
            Err(error) => {
                tracing::warn!(%error, "wake checkpoint writer unavailable");
                None
            }
        }
    }

    fn with_sink(write: impl Fn(WakeRuntimeState) + Send + 'static) -> std::io::Result<Self> {
        let shared = Arc::new((Mutex::new(WakeMailbox::default()), Condvar::new()));
        let worker = Arc::clone(&shared);
        std::thread::Builder::new()
            .name("apollo-wake-writer".into())
            .spawn(move || {
                let (lock, ready) = &*worker;
                loop {
                    let snapshot = {
                        let mut mailbox = ready
                            .wait_while(lock.lock_recover(), |m| m.pending.is_none() && !m.closed)
                            .unwrap_or_else(|error| error.into_inner());
                        mailbox.pending.take()
                    };
                    let Some(snapshot) = snapshot else { return };
                    write(snapshot);
                }
            })?;
        Ok(Self(shared))
    }

    pub fn submit(&self, snapshot: WakeRuntimeState) {
        let (lock, ready) = &*self.0;
        lock.lock_recover().pending = Some(snapshot);
        ready.notify_one();
    }
}

impl Drop for WakeStateWriter {
    fn drop(&mut self) {
        let (lock, ready) = &*self.0;
        lock.lock_recover().closed = true;
        ready.notify_one();
    }
}

#[derive(Default)]
pub(super) struct WakeTick {
    pub grace_active: bool,
    pub detected: bool,
    pub checkpoint: Option<WakeRuntimeState>,
}

pub(super) fn native_latency_ms(callback: Option<Instant>, stage_end: Instant) -> Option<u64> {
    let elapsed = stage_end.checked_duration_since(callback?)?;
    Some(elapsed.as_millis().min(u64::MAX as u128) as u64)
}

fn wake_source(
    native: Option<Instant>,
    sleeping: bool,
    wall_gap: ChronoDuration,
) -> Option<&'static str> {
    if sleeping {
        None
    } else if native.is_some() {
        Some("iokit")
    } else if wall_gap > ChronoDuration::seconds(90) {
        Some("wall-gap")
    } else {
        None
    }
}

fn clear_expired_windows(state: &mut WakeRuntimeState, now: chrono::DateTime<Utc>) -> bool {
    let grace_expired = state
        .post_wake_grace_until
        .as_ref()
        .is_some_and(|deadline| deadline <= &now);
    let retired_reclaim_window_present = state.post_wake_reclaim_until.is_some();

    if grace_expired {
        state.post_wake_grace_until = None;
    }
    if retired_reclaim_window_present {
        state.post_wake_reclaim_until = None;
    }
    grace_expired || retired_reclaim_window_present
}

/// Run one wake-detection tick.
///
/// Returns the active grace state, detection flag, and any dirty checkpoint.
/// The caller finishes protected wake work before submitting the checkpoint.
///
/// # Parameters
/// - `state` — Shared daemon state (process, frozen_state, policy, metrics).
/// - `signal_intel` — Signal intelligence (reset on wake).
/// - `outcome_tracker` — Outcome tracker (reset on wake).
/// - `wake_unfreeze_queue` — Staggered-drain queue; frozen PIDs are appended here.
/// - `display_turbo` — Display-off turbo (turbo PIDs queued and cleared on wake).
#[allow(clippy::too_many_arguments)]
pub(super) fn run_wake_tick(
    state: &SharedState,
    signal_intel: &mut SignalIntelligence,
    outcome_tracker: &mut OutcomeTracker,
    wake_unfreeze_queue: &mut VecDeque<u32>,
    display_turbo: &mut DisplayTurbo,
    native_wake: Option<Instant>,
    sleeping: bool,
) -> WakeTick {
    let now_wall = Utc::now();
    let mut wake_just_detected = false;
    let mut process_guard = state.process.lock_recover();
    let wake_jump = now_wall - process_guard.wake_state.last_cycle_wallclock;
    let mut wake_state_changed = clear_expired_windows(&mut process_guard.wake_state, now_wall);
    let mut grace_active = process_guard
        .wake_state
        .post_wake_grace_until
        .map(|t| t > now_wall)
        .unwrap_or(false);
    if let Some(source) = wake_source(native_wake, sleeping, wake_jump) {
        tracing::info!(
            target: "apollo.wake",
            source,
            callback_to_tick_ms = ?native_wake.map(|at| at.elapsed().as_millis() as u64),
            "wake observed by control loop"
        );
        // Treat as wake: engage grace window and queue all frozen PIDs.
        wake_just_detected = true;
        process_guard.wake_state.last_wake_at = Some(now_wall);
        process_guard.wake_state.post_wake_grace_until =
            Some(now_wall + ChronoDuration::seconds(60));
        // Global reclaim after wake is retired. Cold caches are useful and a
        // wake is a sensitive recovery period, not evidence of OOM.
        process_guard.wake_state.post_wake_reclaim_until = None;
        grace_active = true;
        wake_state_changed = true;

        // Reset volatile filter state. Pre-sleep Kalman position +
        // OutcomeTracker short-window deltas reflect a system that was
        // idle/paused for arbitrary time; without a reset they inject
        // phantom velocity/drift into the first post-wake decisions.
        // Long-term learned state (R, weights, EMAs) is preserved.
        signal_intel.reset_after_wake();
        outcome_tracker.reset_after_wake();

        // Staggered wake unfreeze: queue PIDs instead of mass SIGCONT.
        // Draining 5 PIDs/cycle avoids 1-3GB decompression spike on 8GB M1.
        // Priority: interactive PIDs first (user notices their latency).
        // [Nygard 2018 — bulkhead: bound blast radius of state transitions]
        let frozen_state = state.frozen_state.lock_recover();
        let interactive_pats = state
            .policy
            .lock_recover()
            .learned_policy
            .interactive_patterns
            .clone();
        let mut interactive_pids = Vec::new();
        let mut other_pids = Vec::new();
        for (&pid, entry) in frozen_state.iter() {
            let name = entry.process_name.as_deref().unwrap_or("");
            if interactive_pats
                .iter()
                .any(|pat| name.contains(pat.as_str()))
            {
                interactive_pids.push(pid);
            } else {
                other_pids.push(pid);
            }
        }
        // Interactive first, then the rest.
        // PIDs stay in frozen_state until actually SIGCONTed in the drain
        // loop — crash mid-drain won't orphan them.
        wake_unfreeze_queue.clear();
        wake_unfreeze_queue.extend(interactive_pids);
        wake_unfreeze_queue.extend(other_pids);

        // Turbo PIDs are already represented in frozen_state; only clear the
        // display-specific ownership after the shared queue has captured them.
        display_turbo.clear_frozen();

        {
            let mut metrics = state.metrics.lock_recover();
            metrics.metrics.wake_events += 1;
            metrics.metrics.post_wake_grace_entries += 1;
        }
    }
    process_guard.wake_state.last_cycle_wallclock = now_wall;
    // `last_cycle_wallclock` is intentionally runtime-only and is not part of
    // WakeStatePersisted. Persisting every cycle therefore rewrote identical
    // JSON and dominated the Sense stage. Snapshot only semantic changes.
    WakeTick {
        grace_active,
        detected: wake_just_detected,
        checkpoint: wake_state_changed.then(|| process_guard.wake_state.clone()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wake_spans_are_increments_not_cumulative_latencies() {
        let mut trace = WakeProfile::start();
        let start = trace.previous;
        trace.mark_at("pre_drain", start + std::time::Duration::from_millis(162));
        trace.mark_at("cleanup", start + std::time::Duration::from_millis(1473));
        assert_eq!(trace.spans[0].1, 162_000);
        assert_eq!(trace.spans[1].1, 1_311_000);
    }

    #[test]
    fn wake_tick_does_not_write_to_disk() {
        let (_, handler) = include_str!("daemon_wake_handler.rs")
            .split_once("fn run_wake_tick(")
            .unwrap();
        let (handler, _) = handler.split_once("#[cfg(test)]").unwrap();
        assert!(!handler.contains("write_wake_state("));
    }

    #[test]
    fn blocked_checkpoint_writer_keeps_only_the_latest_pending_snapshot() {
        use std::sync::mpsc;
        use std::time::Duration;

        let start = Utc::now();
        let timeout = Duration::from_secs(2);
        let (observed, result) = mpsc::channel();
        let (unblock, blocked) = mpsc::channel();
        let writer = WakeStateWriter::with_sink(move |state| {
            observed.send(state.last_cycle_wallclock).unwrap();
            if state.last_cycle_wallclock == start {
                blocked.recv_timeout(timeout).unwrap();
            }
        })
        .unwrap();

        writer.submit(wake_state(start));
        assert_eq!(result.recv_timeout(timeout).unwrap(), start);
        writer.submit(wake_state(start + ChronoDuration::seconds(1)));
        let latest = start + ChronoDuration::seconds(2);
        writer.submit(wake_state(latest));
        drop(writer);
        unblock.send(()).unwrap();
        assert_eq!(result.recv_timeout(timeout).unwrap(), latest);
        assert_eq!(
            result.recv_timeout(timeout),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
    }

    #[test]
    fn native_wake_timing_reports_only_ordered_native_endpoints() {
        use std::time::Duration;

        let callback = Instant::now();
        let first_completed = callback + Duration::from_millis(51);
        assert_eq!(native_latency_ms(Some(callback), first_completed), Some(51));
        assert_eq!(native_latency_ms(Some(callback), callback), Some(0));
        assert_eq!(native_latency_ms(None, first_completed), None);
        assert_eq!(native_latency_ms(Some(first_completed), callback), None);
    }

    #[test]
    fn native_wake_wins_over_fallback_and_short_sleeps_need_no_wall_gap() {
        let event = Some(Instant::now());
        assert_eq!(
            wake_source(event, false, ChronoDuration::zero()),
            Some("iokit")
        );
        assert_eq!(
            wake_source(event, false, ChronoDuration::seconds(95)),
            Some("iokit")
        );
        assert_eq!(
            wake_source(None, false, ChronoDuration::seconds(95)),
            Some("wall-gap")
        );
        assert_eq!(wake_source(event, true, ChronoDuration::seconds(95)), None);
        assert_eq!(
            wake_source(None, false, ChronoDuration::seconds(-100)),
            None
        );
        assert_eq!(wake_source(None, false, ChronoDuration::seconds(1)), None);
    }

    fn wake_state(now: chrono::DateTime<Utc>) -> WakeRuntimeState {
        WakeRuntimeState {
            last_cycle_wallclock: now,
            last_wake_at: None,
            post_wake_grace_until: None,
            post_wake_reclaim_until: None,
            post_wake_policy: "grace-60s".to_string(),
        }
    }

    #[test]
    fn clear_expired_windows_clears_both_and_requests_persist() {
        let now = Utc::now();
        let mut state = wake_state(now);
        state.post_wake_grace_until = Some(now - ChronoDuration::seconds(1));
        state.post_wake_reclaim_until = Some(now - ChronoDuration::seconds(2));

        assert!(clear_expired_windows(&mut state, now));
        assert!(state.post_wake_grace_until.is_none());
        assert!(state.post_wake_reclaim_until.is_none());
    }

    #[test]
    fn retired_reclaim_window_is_cleared_even_if_legacy_deadline_is_active() {
        let now = Utc::now();
        let mut state = wake_state(now);
        state.post_wake_grace_until = Some(now + ChronoDuration::seconds(60));
        state.post_wake_reclaim_until = Some(now + ChronoDuration::seconds(90));

        assert!(clear_expired_windows(&mut state, now));
        assert!(state.post_wake_grace_until.is_some());
        assert!(state.post_wake_reclaim_until.is_none());
    }
}

//! # Daemon Reactor
//!
//! kqueue-based event reactor extracted from main.rs (Wave 12).
//! [Fowler 2004] Strangler Fig — pure move, no semantic change.
//!
//! ## Responsibilities
//! - Registers kqueue notifications: thermal, launchd-fork, power
//! - Polls kernel memory pressure level each iteration (~1µs sysctl)
//! - Pulses `reactor_pulses` counter each iteration (liveness proof for watchdog)
//! - Wakes immediately for resource transitions; coalesces launch bursts
//! - Signals resource_interrupt flags (thermal/power/memory)
//!
//! ## Thread model
//! Runs in a dedicated background thread spawned by main().
//! Terminates when `state.stop` OR the passed `stop_requested` flag is set.

use std::ffi::CString;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use apollo_engine::engine::daemon_state::SharedState;
use apollo_engine::engine::lock_ext::LockRecover;
use chrono::Utc;

/// Fast-tick window after a reactor event (seconds).
pub const REACTOR_FAST_TICK_SECS: u64 = 30;

#[link(name = "System")]
extern "C" {
    fn notify_cancel(token: libc::c_int) -> u32;
    fn notify_register_file_descriptor(
        name: *const libc::c_char,
        out_fd: *mut libc::c_int,
        flags: libc::c_int,
        out_token: *mut libc::c_int,
    ) -> u32;
}

const SPAWN_WINDOW: Duration = Duration::from_millis(500);
const HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Default)]
pub(super) struct ReactorUrgency(Mutex<Option<Instant>>);

impl ReactorUrgency {
    fn raise(&self, until: Instant) {
        let mut pending = self.0.lock_recover();
        *pending = extend_fast_tick(*pending, until);
    }

    pub(super) fn pending(&self, now: Instant) -> bool {
        self.0.lock_recover().is_some_and(|until| now < until)
    }

    pub(super) fn take(&self, now: Instant) -> bool {
        self.0
            .lock_recover()
            .take()
            .is_some_and(|until| now < until)
    }
}

pub(super) struct ReactorHeartbeat {
    last_pulse: u64,
    last_progress: Instant,
}

impl ReactorHeartbeat {
    pub(super) fn new(now: Instant) -> Self {
        Self {
            last_pulse: 0,
            last_progress: now,
        }
    }

    pub(super) fn stalled(&mut self, now: Instant, pulse: u64) -> bool {
        if pulse != self.last_pulse {
            self.last_pulse = pulse;
            self.last_progress = now;
        }
        now.saturating_duration_since(self.last_progress) >= HEARTBEAT_TIMEOUT
    }
}

pub(super) fn extend_fast_tick(old: Option<Instant>, until: Instant) -> Option<Instant> {
    Some(old.map_or(until, |old| old.max(until)))
}

pub(super) fn event_weight(previous: f64, urgent: bool) -> f64 {
    if urgent {
        1.0
    } else {
        previous * 0.75
    }
}

#[derive(Default)]
struct SpawnWake {
    last: Option<Instant>,
    pending: bool,
}

struct WakeRequest {
    wake: bool,
    urgent: bool,
    includes_spawn: bool,
}

impl SpawnWake {
    fn timeout(&self, now: Instant) -> Duration {
        if self.pending {
            if let Some(last) = self.last {
                return SPAWN_WINDOW.saturating_sub(now.saturating_duration_since(last));
            }
        }
        Duration::from_secs(1)
    }

    fn route(&mut self, now: Instant, spawn: bool, immediate: bool) -> WakeRequest {
        self.pending |= spawn;
        let includes_spawn =
            self.pending && (immediate || self.last.is_none() || self.timeout(now).is_zero());
        if includes_spawn {
            self.pending = false;
            self.last = Some(now);
        }
        WakeRequest {
            wake: immediate || includes_spawn,
            urgent: immediate,
            includes_spawn,
        }
    }
}

fn thermal_reading(raw: Option<isize>) -> (&'static str, bool) {
    match raw {
        Some(0) => ("nominal", false),
        Some(1) => ("moderate", false),
        Some(2) => ("serious", true),
        Some(3) => ("critical", true),
        _ => ("unknown", false),
    }
}

#[allow(unexpected_cfgs)] // objc 0.2 selector macros reference the legacy cargo-clippy cfg.
fn system_thermal() -> (&'static str, bool) {
    use objc::{
        msg_send,
        runtime::{Class, Object},
        sel, sel_impl,
    };
    thermal_reading(objc::rc::autoreleasepool(|| unsafe {
        let class = Class::get("NSProcessInfo")?;
        let process: *mut Object = msg_send![class, processInfo];
        if process.is_null() {
            return None;
        }
        let level: isize = msg_send![process, thermalState];
        Some(level)
    }))
}

/// kqueue reactor loop — runs until `state.stop` or `stop_requested` is set.
///
/// Registers OS notifications for thermal, power, and process-fork events.
/// Each loop iteration pulses `reactor_pulses` so the main loop watchdog can
/// distinguish a live-but-quiet reactor from a crashed one.
///
/// # Safety
/// Uses raw `libc` kqueue / kevent / notify APIs. All fd lifetimes are
/// confined to this function; fds are closed before return. The `unsafe`
/// invariant is: every `kevent` fd registered here is either a valid OS fd
/// returned by `notify_register_file_descriptor` (positive) or -1 (sentinel
/// that is never read from).
pub(super) fn run_reactor(
    state: SharedState,
    stop_requested: &AtomicBool,
    urgency: &ReactorUrgency,
) -> anyhow::Result<()> {
    unsafe {
        let kq = libc::kqueue();
        if kq == -1 {
            state.metrics.lock_recover().reactor_status.last_error =
                Some("kqueue failed".to_string());
            return Ok(());
        }

        // Memory pressure via sysctl polling (all push APIs are broken on macOS 15).
        // Polls kern.memorystatus_vm_pressure_level (~1µs) on each loop iteration.
        let mut pressure_monitor =
            apollo_engine::engine::dispatch_pressure::KernelPressureMonitor::new();

        // notify → thermal
        let mut thermal_fd: libc::c_int = -1;
        let mut thermal_token: libc::c_int = 0;
        let thermal_name = CString::new("com.apple.system.thermalpressurelevel")
            .expect("static string should not contain NUL");
        let thermal_reg = notify_register_file_descriptor(
            thermal_name.as_ptr(),
            &mut thermal_fd,
            0,
            &mut thermal_token,
        );
        if thermal_reg != 0 {
            state.metrics.lock_recover().reactor_status.last_error = Some(format!(
                "thermal notify_register_file_descriptor failed: {thermal_reg}"
            ));
        }
        if thermal_reg == 0 && thermal_fd >= 0 {
            let kev = libc::kevent {
                ident: thermal_fd as usize,
                filter: libc::EVFILT_READ,
                flags: libc::EV_ADD | libc::EV_ENABLE,
                fflags: 0,
                data: 0,
                udata: 2 as *mut libc::c_void, // ID 2 = Thermal
            };
            let _ = libc::kevent(kq, &kev, 1, std::ptr::null_mut(), 0, std::ptr::null());
        }

        // notify → lifecycle spawn
        // NOTE: com.apple.launchd.spawn is a private notification and never
        // delivers to external processes (reactor_events_spawn stays 0).
        // Replaced with EVFILT_PROC NOTE_FORK on launchd PID 1 — fires on
        // every process fork from launchd, which is the actual mechanism we
        // wanted to observe.

        let launchd_kev = libc::kevent {
            ident: 1, // launchd PID
            filter: libc::EVFILT_PROC,
            flags: libc::EV_ADD | libc::EV_ENABLE | libc::EV_CLEAR,
            fflags: libc::NOTE_FORK,
            data: 0,
            udata: 3 as *mut libc::c_void, // ID 3 = Lifecycle
        };
        let fork_rc = libc::kevent(
            kq,
            &launchd_kev,
            1,
            std::ptr::null_mut(),
            0,
            std::ptr::null(),
        );
        if fork_rc < 0 {
            let errno = *libc::__error();
            state.metrics.lock_recover().reactor_status.last_error = Some(format!(
                "EVFILT_PROC NOTE_FORK on launchd failed errno={errno}"
            ));
        }

        // notify → power
        let mut power_fd: libc::c_int = -1;
        let mut power_token: libc::c_int = 0;
        let power_name = CString::new("com.apple.system.powersources.source")
            .expect("static string should not contain NUL");
        let power_reg = notify_register_file_descriptor(
            power_name.as_ptr(),
            &mut power_fd,
            0,
            &mut power_token,
        );
        if power_reg != 0 {
            state.metrics.lock_recover().reactor_status.last_error = Some(format!(
                "power notify_register_file_descriptor failed: {power_reg}"
            ));
        }
        if power_reg == 0 && power_fd >= 0 {
            let kev = libc::kevent {
                ident: power_fd as usize,
                filter: libc::EVFILT_READ,
                flags: libc::EV_ADD | libc::EV_ENABLE,
                fflags: 0,
                data: 0,
                udata: 4 as *mut libc::c_void, // ID 4 = Power
            };
            let _ = libc::kevent(kq, &kev, 1, std::ptr::null_mut(), 0, std::ptr::null());
        }

        let mut out_ev = std::mem::zeroed::<libc::kevent>();
        let mut gate = SpawnWake::default();
        let mut next_thermal = Instant::now();
        let mut last_level = None;
        while !state.stop.load(Ordering::Acquire) && !stop_requested.load(Ordering::Acquire) {
            let before = Instant::now();
            let wait = gate
                .timeout(before)
                .min(next_thermal.saturating_duration_since(before));
            let timeout = libc::timespec {
                tv_sec: wait.as_secs() as _,
                tv_nsec: wait.subsec_nanos() as _,
            };
            let n = libc::kevent(kq, std::ptr::null(), 0, &mut out_ev, 1, &timeout);
            let now = Instant::now();

            if n < 0 && *libc::__error() != libc::EINTR {
                state.metrics.lock_recover().reactor_status.last_error =
                    Some(format!("kevent: {}", std::io::Error::last_os_error()));
                break;
            }
            let id = if n > 0 { out_ev.udata as usize } else { 0 };
            let mut immediate = false;
            let mut important = false;
            if let Some(level) = pressure_monitor.poll() {
                use apollo_engine::engine::dispatch_pressure::KernelPressureLevel;
                if level >= KernelPressureLevel::Warning {
                    state
                        .resource_interrupt
                        .memory_signal
                        .store(true, Ordering::Release);
                    important = true;
                }
                state.metrics.lock_recover().reactor_status.events_mem += 1;
                immediate = true;
            }
            let mut delivered = id != 0;
            if id == 2 || id == 4 {
                let fd = if id == 2 { thermal_fd } else { power_fd };
                // notify(3) writes a registration token, never a thermal or power level.
                let mut token = 0i32;
                let len = libc::read(
                    fd,
                    (&mut token as *mut i32).cast(),
                    std::mem::size_of::<i32>(),
                );
                delivered = len == std::mem::size_of::<i32>() as isize;
                if !(delivered || len < 0 && matches!(*libc::__error(), libc::EINTR | libc::EAGAIN))
                {
                    let mut del = out_ev;
                    del.flags = libc::EV_DELETE;
                    libc::kevent(kq, &del, 1, std::ptr::null_mut(), 0, std::ptr::null());
                    state.metrics.lock_recover().reactor_status.last_error =
                        Some(format!("notify read failed for source {id}"));
                }
            }
            immediate |= id == 2 && delivered;
            if (id == 2 && delivered) || now >= next_thermal {
                let (level, hot) = system_thermal();
                next_thermal = now + Duration::from_secs(10);
                if last_level != Some(level) {
                    state.metrics.lock_recover().thermal_level_real = level.to_owned();
                    immediate |= last_level.is_some() || hot;
                    if hot {
                        important = true;
                        state
                            .resource_interrupt
                            .thermal_signal
                            .store(true, Ordering::Release);
                    }
                    last_level = Some(level);
                }
            }
            if id == 4 && delivered {
                state
                    .resource_interrupt
                    .power_signal
                    .store(true, Ordering::Release);
                immediate = true;
                important = true;
            }

            let request = gate.route(now, id == 3 && delivered, immediate);
            // On the first completed iteration after a stall, republish even an
            // unchanged thermal sample; the watchdog invalidated the old one.
            {
                let mut m = state.metrics.lock_recover();
                if m.reactor_status.mode == "degraded" {
                    m.reactor_status.mode = "normal".into();
                    m.reactor_status.health =
                        if m.metrics.collector_pressure_alive && m.metrics.collector_smc_alive {
                            "ok".into()
                        } else {
                            "collector-stalled".into()
                        };
                    m.thermal_level_real = last_level.unwrap_or("unknown").into();
                }
                if delivered {
                    let r = &mut m.reactor_status;
                    r.events_total += 1;
                    r.last_event_at = Some(Utc::now());

                    match id {
                        2 => r.events_thermal += 1,
                        3 => r.events_spawn += 1,
                        4 => r.events_power += 1,
                        _ => {}
                    }
                }
                if request.includes_spawn {
                    m.reactor_status.spawn_wake_requests += 1;
                }
                if request.urgent && important {
                    let until = now + Duration::from_secs(REACTOR_FAST_TICK_SECS);
                    urgency.raise(until);
                    m.fast_tick_until = extend_fast_tick(m.fast_tick_until, until);
                }
            }
            if request.wake {
                let (lock, cvar) = &*state.cycle_condvar;
                *lock.lock_recover() = true;
                cvar.notify_one();
            }
            apollo_engine::engine::lse_counters::LSE_COUNTERS.increment_reactor_pulses();
        }

        if thermal_reg == 0 {
            notify_cancel(thermal_token);
        }
        if power_reg == 0 {
            notify_cancel(power_token);
        }
        libc::close(kq);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reporting_does_not_ack_an_alert_or_feed_the_event_tail() {
        use apollo_engine::engine::lse_counters::LockFreeMetrics;
        let ingress = ReactorUrgency::default();
        let report = LockFreeMetrics::new();
        let now = Instant::now();
        let until = now + Duration::from_secs(1);
        ingress.raise(until);
        report.set_reactor_event_weight(0.9);
        assert!(ingress.pending(now));
        let raw = event_weight(0.0, ingress.take(now));
        assert_eq!(raw, 1.0);
        assert!(!ingress.take(now));
        ingress.raise(until);
        assert!(!ingress.pending(until));
        assert!(!ingress.take(until));
        assert_eq!(event_weight(raw, false), 0.75);
        assert_eq!(event_weight(0.0, false), 0.0);
    }

    #[test]
    fn heartbeat_expires_even_after_a_successful_first_pulse() {
        let start = Instant::now();
        let mut watch = ReactorHeartbeat::new(start);
        let secs = Duration::from_secs;
        assert!(!watch.stalled(start + secs(1), 1));
        assert!(!watch.stalled(start + secs(60), 1));
        assert!(watch.stalled(start + secs(61), 1));
        assert!(!watch.stalled(start + secs(62), 2));
        assert!(ReactorHeartbeat::new(start).stalled(start + secs(60), 0));
    }

    #[test]
    fn fast_lease_cannot_shorten_another_source() {
        let t = Instant::now();
        let a = t + Duration::from_secs(30);
        let b = t + Duration::from_secs(15);
        assert_eq!(extend_fast_tick(Some(a), b), Some(a));
        assert_eq!(extend_fast_tick(Some(b), a), Some(a));
        assert_eq!(extend_fast_tick(None, b), Some(b));
    }

    #[test]
    fn burst_has_leading_and_trailing_wakes_without_granting_urgency() {
        let t = Instant::now();
        let mut gate = SpawnWake::default();
        let mut wakes = 0;
        for ms in 0..191 {
            let p = gate.route(t + Duration::from_millis(ms), true, false);
            wakes += usize::from(p.wake);
            assert!(!p.urgent);
        }
        assert_eq!(wakes, 1);
        assert_eq!(
            gate.timeout(t + Duration::from_millis(190)),
            Duration::from_millis(310)
        );
        assert!(
            gate.route(t + Duration::from_millis(500), false, false)
                .wake
        );
        assert!(
            !gate
                .route(t + Duration::from_millis(501), false, false)
                .wake
        );
    }

    #[test]
    fn urgent_event_bypasses_and_satisfies_pending_spawn() {
        let t = Instant::now();
        let mut gate = SpawnWake::default();
        gate.route(t, true, false);
        assert!(!gate.route(t, true, false).wake);
        let urgent = gate.route(t, false, true);
        assert!(urgent.urgent && urgent.wake);
        assert!(!gate.route(t + Duration::from_secs(1), false, false).wake);
        assert!(gate.route(t + Duration::from_secs(2), true, false).wake);
    }

    #[test]
    fn sustained_burst_keeps_periodic_visibility() {
        let t = Instant::now();
        let mut gate = SpawnWake::default();
        let wakes: Vec<_> = (0..=1500)
            .filter(|ms| gate.route(t + Duration::from_millis(*ms), true, false).wake)
            .collect();
        assert_eq!(wakes, [0, 500, 1000, 1500]);
        assert!(!gate.route(t + Duration::from_secs(2), false, false).wake);
    }

    #[test]
    fn native_thermal_read_is_consistent_with_foundation_mapping() {
        let (level, hot) = system_thermal();
        assert!(matches!(
            level,
            "nominal" | "moderate" | "serious" | "critical" | "unknown"
        ));
        assert_eq!(hot, matches!(level, "serious" | "critical"));
    }

    #[test]
    fn only_measured_thermal_states_have_severity() {
        for (raw, level, hot) in [
            (0, "nominal", false),
            (1, "moderate", false),
            (2, "serious", true),
            (3, "critical", true),
            (999, "unknown", false),
        ] {
            assert_eq!(thermal_reading(Some(raw)), (level, hot));
        }
        assert_eq!(thermal_reading(None), ("unknown", false));
    }
}

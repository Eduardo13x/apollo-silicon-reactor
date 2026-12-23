//! IOKit sleep/wake notifications. The callback never waits for daemon work.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

#[cfg(target_os = "macos")]
const K_IO_MESSAGE_CAN_SYSTEM_SLEEP: u32 = 0xe0000270;

type CycleSignal = Arc<(Mutex<bool>, Condvar)>;

/// One reader and one replaceable result per slow sensor. Neither the
/// caller nor shutdown waits for a native query.
pub(super) struct PowerSampler<T> {
    power: SleepNotifier,
    generation: Arc<AtomicU64>,
    refresh: std::sync::mpsc::SyncSender<()>,
    sample: Arc<Mutex<Option<PowerSample<T>>>>,
}

struct PowerSample<T> {
    epoch: u64,
    generation: u64,
    started: Instant,
    value: T,
}

impl<T: Clone + Send + 'static> PowerSampler<T> {
    pub(super) fn start(
        name: &str,
        power: SleepNotifier,
        interval: Duration,
        mut read: impl FnMut(u64, u64, Instant) -> T + Send + 'static,
    ) -> Self {
        use std::sync::mpsc::{sync_channel, RecvTimeoutError};

        let (refresh, requests) = sync_channel(1);
        let sample = Arc::new(Mutex::new(None));
        let generation = Arc::new(AtomicU64::new(0));
        let sampler = Self {
            power: power.clone(),
            generation: generation.clone(),
            refresh,
            sample: sample.clone(),
        };
        let worker = std::thread::Builder::new()
            .name(name.into())
            .spawn(move || loop {
                let epoch = power.power_epoch();
                let revision = generation.load(Ordering::Acquire);
                let started = Instant::now();
                if power.is_awake_epoch(epoch) {
                    let value = read(epoch, revision, started);
                    if power.is_awake_epoch(epoch) && generation.load(Ordering::Acquire) == revision
                    {
                        let Ok(mut slot) = sample.lock() else { break };
                        *slot = Some(PowerSample {
                            epoch,
                            generation: revision,
                            started,
                            value,
                        });
                    }
                }
                let remaining = interval
                    .saturating_sub(started.elapsed())
                    .max(Duration::from_millis(100));
                if let Err(RecvTimeoutError::Disconnected) = requests.recv_timeout(remaining) {
                    break;
                }
            });
        if let Err(error) = worker {
            tracing::warn!(name, %error, "sensor unavailable; no inline retry");
        }
        sampler
    }

    pub(super) fn invalidate(&self) {
        self.generation.fetch_add(1, Ordering::AcqRel);
        self.refresh();
    }

    pub(super) fn refresh(&self) {
        let _ = self.refresh.try_send(());
    }

    pub(super) fn latest(&self, ttl: Duration) -> Option<(Instant, T)> {
        let slot = self.sample.try_lock().ok()?;
        let result = slot.as_ref()?;
        (result.started.elapsed() < ttl
            && self.power.is_awake_epoch(result.epoch)
            && result.generation == self.generation.load(Ordering::Acquire))
        .then(|| (result.started, result.value.clone()))
    }
}

/// Shared flag: set to `true` when the system is about to sleep.
/// The daemon main loop checks this each cycle and performs memory flush.
/// Reset to `false` after the flush is performed.
#[derive(Clone)]
pub struct SleepNotifier {
    will_sleep: Arc<AtomicBool>,
    /// Odd until powered on. Even generations distinguish two awake periods
    /// even when a worker misses both callbacks between consecutive polls.
    power_epoch: Arc<AtomicU64>,
    pending_wake: Arc<Mutex<Option<Instant>>>,
    cycle_signal: CycleSignal,
    /// Whether we successfully registered with IOKit.
    pub available: bool,
}

impl Default for SleepNotifier {
    fn default() -> Self {
        Self::new()
    }
}

impl SleepNotifier {
    pub fn new() -> Self {
        Self::with_cycle_signal(Arc::new((Mutex::new(false), Condvar::new())))
    }

    pub fn with_cycle_signal(cycle_signal: CycleSignal) -> Self {
        let notifier = Self::unregistered(cycle_signal);
        #[cfg(target_os = "macos")]
        let notifier = Self {
            available: spawn_iokit_listener(notifier.clone()),
            ..notifier
        };
        notifier
    }

    fn unregistered(cycle_signal: CycleSignal) -> Self {
        Self {
            will_sleep: Arc::new(AtomicBool::new(false)),
            power_epoch: Arc::new(AtomicU64::new(0)),
            pending_wake: Arc::new(Mutex::new(None)),
            cycle_signal,
            available: false,
        }
    }

    #[cfg(any(target_os = "macos", test))]
    fn publish_sleep(&self) {
        self.power_epoch.fetch_or(1, Ordering::Release);
        self.will_sleep.store(true, Ordering::Release);
    }

    #[cfg(any(target_os = "macos", test))]
    fn publish_wake(&self, occurred_at: Instant) {
        let (pending, ready) = &*self.cycle_signal;
        let mut pending = pending.lock().unwrap_or_else(|error| error.into_inner());
        *self
            .pending_wake
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(occurred_at);
        self.will_sleep.store(false, Ordering::Release);
        // The IOKit listener is the sole writer; duplicate notifications
        // without an intervening sleep don't start another generation.
        if self.is_sleeping() {
            self.power_epoch.fetch_add(1, Ordering::Release);
        }
        *pending = true;
        ready.notify_one();
    }

    pub fn take_wake(&self) -> Option<Instant> {
        self.pending_wake
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take()
    }

    pub fn wait_for_wake(&self, timeout: Duration) -> bool {
        self.wait_for_wake_or(timeout, || false)
    }

    /// Normal cycle notifications cannot bypass the floor. An urgent producer
    /// must publish its latch before notifying through the same cycle signal.
    pub fn wait_for_wake_or(&self, timeout: Duration, urgent: impl Fn() -> bool) -> bool {
        let (pending, ready) = &*self.cycle_signal;
        let guard = pending.lock().unwrap_or_else(|error| error.into_inner());
        let should_wait = || {
            !urgent()
                && self
                    .pending_wake
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .is_none()
        };
        let (_guard, _) = ready
            .wait_timeout_while(guard, timeout, |_| should_wait())
            .unwrap_or_else(|error| error.into_inner());
        !should_wait()
    }

    /// Check if a sleep event is pending. Non-blocking.
    pub fn will_sleep_pending(&self) -> bool {
        self.will_sleep.load(Ordering::Acquire)
    }

    /// True from pre-sleep until system has powered on after wake.
    /// Gate non-critical disk writes on `!is_sleeping()` to avoid burning
    /// the macOS daily disk-write budget (~2GB/day) during idle sleep periods.
    pub fn is_sleeping(&self) -> bool {
        self.power_epoch() & 1 != 0
    }

    pub fn power_epoch(&self) -> u64 {
        self.power_epoch.load(Ordering::Acquire)
    }

    pub fn is_awake_epoch(&self, epoch: u64) -> bool {
        epoch & 1 == 0 && self.power_epoch() == epoch
    }

    /// Acknowledge the sleep event after performing the flush.
    pub fn acknowledge(&self) {
        self.will_sleep.store(false, Ordering::Release);
    }
}

// ── IOKit FFI ────────────────────────────────────────────────────────────────

#[cfg(target_os = "macos")]
fn spawn_iokit_listener(sleep: SleepNotifier) -> bool {
    use std::os::raw::c_void;

    // IOKit power management types.
    type IONotificationPortRef = *mut c_void;
    type IOReturn = i32;

    const K_IO_MESSAGE_SYSTEM_WILL_SLEEP: u32 = 0xe0000280;
    // CoreFoundation types for run loop.
    type CFRunLoopRef = *mut c_void;
    type CFRunLoopSourceRef = *mut c_void;
    type CFStringRef = *const c_void;

    const K_IO_MESSAGE_SYSTEM_HAS_POWERED_ON: u32 = 0xe0000300;

    extern "C" {
        fn IORegisterForSystemPower(
            refcon: *mut c_void,
            notify_port: *mut IONotificationPortRef,
            callback: unsafe extern "C" fn(
                refcon: *mut c_void,
                service: u32,
                message_type: u32,
                message_argument: *mut c_void,
            ),
            notifier: *mut u32,
        ) -> u32;

        fn IONotificationPortGetRunLoopSource(
            notify_port: IONotificationPortRef,
        ) -> CFRunLoopSourceRef;

        fn IOAllowPowerChange(kernel_port: u32, notification_id: isize) -> IOReturn;
        fn CFRunLoopGetCurrent() -> CFRunLoopRef;
        fn CFRunLoopAddSource(rl: CFRunLoopRef, source: CFRunLoopSourceRef, mode: CFStringRef);
        fn CFRunLoopRun();

        static kCFRunLoopDefaultMode: CFStringRef;
    }

    struct CallbackCtx {
        sleep: SleepNotifier,
        root_port: u32,
    }

    unsafe extern "C" fn power_callback(
        refcon: *mut c_void,
        _service: u32,
        message_type: u32,
        message_argument: *mut c_void,
    ) {
        let ctx = &*(refcon as *const CallbackCtx);
        match message_type {
            K_IO_MESSAGE_SYSTEM_WILL_SLEEP => {
                ctx.sleep.publish_sleep();
                IOAllowPowerChange(ctx.root_port, message_argument as isize);
            }
            K_IO_MESSAGE_CAN_SYSTEM_SLEEP => {
                // We always allow sleep — we just want the pre-notification.
                IOAllowPowerChange(ctx.root_port, message_argument as isize);
            }
            K_IO_MESSAGE_SYSTEM_HAS_POWERED_ON => {
                ctx.sleep.publish_wake(Instant::now());
            }
            _ => {}
        }
    }

    // Spawn a dedicated thread with its own CFRunLoop for IOKit callbacks.
    let (tx, rx) = std::sync::mpsc::channel::<bool>();

    std::thread::Builder::new()
        .name("apollo-sleep-notifier".to_string())
        .spawn(move || unsafe {
            let mut notify_port: IONotificationPortRef = std::ptr::null_mut();
            let mut notifier: u32 = 0;

            // Leak the context — it lives for the process lifetime.
            let ctx = Box::new(CallbackCtx {
                sleep,
                root_port: 0, // will be set after registration
            });
            let ctx_ptr = Box::into_raw(ctx);

            let root_port = IORegisterForSystemPower(
                ctx_ptr as *mut c_void,
                &mut notify_port,
                power_callback,
                &mut notifier,
            );

            if root_port == 0 {
                let _ = tx.send(false);
                // Clean up leaked box on failure.
                drop(Box::from_raw(ctx_ptr));
                return;
            }

            // Store root_port in the context so the callback can use it.
            (*ctx_ptr).root_port = root_port;

            let rls = IONotificationPortGetRunLoopSource(notify_port);
            if rls.is_null() {
                let _ = tx.send(false);
                return;
            }

            CFRunLoopAddSource(CFRunLoopGetCurrent(), rls, kCFRunLoopDefaultMode);
            let _ = tx.send(true);

            // Block forever — this thread's run loop processes IOKit callbacks.
            CFRunLoopRun();
        })
        .ok();

    // Wait for registration result (timeout 2s).
    rx.recv_timeout(std::time::Duration::from_secs(2))
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stalled_probe_never_blocks_readers_or_republishes_across_invalidation() {
        use std::sync::mpsc::channel;
        let power = SleepNotifier::unregistered(Arc::new((Mutex::new(false), Condvar::new())));
        let (entered, calls) = channel();
        let (release, wait) = channel();
        let ttl = Duration::from_secs(5);
        let sampler = PowerSampler::start(
            "test-reader",
            power.clone(),
            Duration::from_secs(60),
            move |epoch, revision, _| {
                let _ = entered.send((epoch, revision));
                let _ = wait.recv_timeout(ttl);
                revision
            },
        );
        assert_eq!(calls.recv_timeout(ttl).unwrap(), (0, 0));
        assert!(sampler.latest(ttl).is_none());
        for _ in 0..128 {
            sampler.invalidate();
        }
        release.send(()).unwrap();
        assert_eq!(calls.recv_timeout(ttl).unwrap(), (0, 128));
        assert!(sampler.latest(ttl).is_none());
        release.send(()).unwrap();
        let deadline = Instant::now() + ttl;
        while sampler.latest(ttl).is_none() {
            assert!(Instant::now() < deadline);
            std::thread::yield_now();
        }
        assert_eq!(sampler.latest(ttl).unwrap().1, 128);
        assert!(sampler.latest(Duration::ZERO).is_none());
        power.publish_sleep();
        assert!(sampler.latest(ttl).is_none());
        power.publish_wake(Instant::now());
        assert!(sampler.latest(ttl).is_none());
        assert!(calls.try_recv().is_err());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn idle_sleep_notification_matches_iokit_header() {
        assert_eq!(K_IO_MESSAGE_CAN_SYSTEM_SLEEP, 0xe0000270);
    }

    #[test]
    fn test_notifier_creation() {
        let notifier = SleepNotifier::new();
        // Should not crash. On macOS it may or may not be available
        // depending on whether we can register with IOKit.
        assert!(!notifier.will_sleep_pending());
    }

    #[test]
    fn test_acknowledge() {
        let notifier = SleepNotifier::new();
        notifier.will_sleep.store(true, Ordering::Release);
        assert!(notifier.will_sleep_pending());
        notifier.acknowledge();
        assert!(!notifier.will_sleep_pending());
    }

    #[test]
    fn a_full_sleep_between_polls_invalidates_work_but_duplicate_callbacks_do_not() {
        let notifier = SleepNotifier::unregistered(Arc::new((Mutex::new(false), Condvar::new())));
        let before = notifier.power_epoch();
        assert!(notifier.is_awake_epoch(before));
        notifier.publish_sleep();
        notifier.publish_sleep();
        notifier.acknowledge();
        assert!(notifier.is_sleeping());
        assert!(!notifier.is_awake_epoch(notifier.power_epoch()));
        notifier.publish_wake(Instant::now());
        let after = notifier.power_epoch();
        notifier.publish_wake(Instant::now());
        assert!(!notifier.is_awake_epoch(before));
        assert!(notifier.is_awake_epoch(after));
    }

    #[test]
    fn native_wake_releases_wait_and_clears_stale_pre_sleep_work() {
        let signal = Arc::new((Mutex::new(false), Condvar::new()));
        let notifier = SleepNotifier::unregistered(signal.clone());
        notifier.publish_sleep();
        let worker = notifier.clone();
        let (lock, ready) = &*signal;
        let guard = lock.lock().unwrap();
        let thread = std::thread::spawn(move || worker.publish_wake(Instant::now()));
        let (guard, _) = ready
            .wait_timeout_while(guard, Duration::from_secs(2), |pending| !*pending)
            .unwrap();
        assert!(*guard);
        drop(guard);
        thread.join().unwrap();
        assert!(!notifier.is_sleeping());
        assert!(!notifier.will_sleep_pending());
        assert!(notifier.take_wake().is_some());
        assert!(notifier.take_wake().is_none());
    }

    #[test]
    fn urgent_predicate_preempts_floor_without_consuming_native_wake() {
        let notifier = SleepNotifier::unregistered(Arc::new((Mutex::new(true), Condvar::new())));
        assert!(!notifier.wait_for_wake_or(Duration::ZERO, || false));
        assert!(notifier.wait_for_wake_or(Duration::ZERO, || true));
        assert!(notifier.take_wake().is_none());
    }

    #[test]
    fn prequeued_wake_bypasses_cadence_and_coalesces_to_latest() {
        let notifier = SleepNotifier::unregistered(Arc::new((Mutex::new(true), Condvar::new())));
        assert!(
            !notifier.wait_for_wake(Duration::ZERO),
            "a reactor pulse is not a native wake"
        );
        let first = Instant::now();
        let latest = first + Duration::from_millis(1);
        notifier.publish_wake(first);
        notifier.publish_wake(latest);
        assert!(notifier.wait_for_wake(Duration::ZERO));
        assert_eq!(notifier.take_wake(), Some(latest));
        assert!(notifier.take_wake().is_none());
    }
}

use apollo_engine::engine::assistant_api::{CognitiveCore, CognitivePersist};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use apollo_engine::engine::daemon_helpers::write_metrics;
use apollo_engine::engine::daemon_state::SharedState;
use apollo_engine::engine::lock_ext::LockRecover;
use apollo_engine::engine::policy_store::write_json;
use apollo_engine::engine::sleep_notifier::SleepNotifier;
use apollo_engine::engine::types::RuntimeMetrics;

struct Pending<T> {
    value: Option<T>,
    closed: bool,
}

struct Lane<T>(Arc<(Mutex<Pending<T>>, Condvar)>);

impl<T: Send + 'static> Lane<T> {
    fn spawn(name: &str, mut consume: impl FnMut(T) + Send + 'static) -> std::io::Result<Self> {
        let shared = Arc::new((
            Mutex::new(Pending {
                value: None,
                closed: false,
            }),
            Condvar::new(),
        ));
        let worker = Arc::clone(&shared);
        std::thread::Builder::new()
            .name(name.into())
            .spawn(move || {
                #[cfg(target_os = "macos")]
                {
                    extern "C" {
                        fn pthread_set_qos_class_self_np(class: u32, relative_priority: i32)
                            -> i32;
                    }
                    // QOS_CLASS_UTILITY in sys/qos.h.
                    unsafe { pthread_set_qos_class_self_np(0x11, 0) };
                }
                let (lock, ready) = &*worker;
                loop {
                    let mut pending = ready
                        .wait_while(lock.lock_recover(), |p| !p.closed && p.value.is_none())
                        .unwrap_or_else(|error| error.into_inner());
                    if pending.closed {
                        break;
                    }
                    let value = pending.value.take().expect("ready value");
                    drop(pending);
                    consume(value);
                }
            })?;
        Ok(Self(shared))
    }

    fn try_update<R>(&self, update: impl FnOnce(&mut Option<T>) -> R) -> Option<R> {
        let (lock, ready) = &*self.0;
        let mut pending = lock.try_lock().ok()?;
        let result = update(&mut pending.value);
        drop(pending);
        ready.notify_one();
        Some(result)
    }
}

impl<T> Drop for Lane<T> {
    fn drop(&mut self) {
        let (lock, ready) = &*self.0;
        lock.lock_recover().closed = true;
        ready.notify_one();
    }
}

#[derive(Default)]
struct WritePermit(AtomicU64);

impl WritePermit {
    fn set_allowed(&self, allowed: bool) {
        let current = self.0.load(Ordering::Relaxed);
        // Only the control loop changes the permit. The low bit is admission;
        // changing it also invalidates any previously queued generation.
        if (current % 2 == 1) != allowed {
            self.0.store(current.wrapping_add(1), Ordering::Release);
        }
    }

    fn current(&self) -> Option<u64> {
        let current = self.0.load(Ordering::Acquire);
        (current % 2 == 1).then_some(current)
    }
}

#[derive(Default)]
struct CheckpointPermits {
    awake: WritePermit,
    profile: WritePermit,
}

struct Checkpoint {
    awake: u64,
    power_epoch: u64,
    metrics: Option<Box<RuntimeMetrics>>,
    profile: Option<u64>,
}

type Assertions = (bool, bool, bool);

#[derive(Clone, Copy)]
struct AssertionSample {
    key: (u64, u64),
    started: Instant,
    value: Assertions,
}

impl AssertionSample {
    fn fresh(&self, key: (u64, u64), now: Instant) -> bool {
        self.key == key
            && now
                .checked_duration_since(self.started)
                .is_some_and(|age| age < Duration::from_secs(15))
    }
}

pub(super) struct AssertionsWorker {
    lane: Lane<(u64, u64)>,
    latest: Arc<Mutex<Option<AssertionSample>>>,
    requested: Option<Instant>,
    generation: u64,
}

impl AssertionsWorker {
    pub(super) fn start(sleep: SleepNotifier) -> Option<Self> {
        let latest = Arc::new(Mutex::new(None));
        let result = Arc::clone(&latest);
        let lane = Lane::spawn("apollo-assertions", move |key: (u64, u64)| {
            if !sleep.is_awake_epoch(key.0) {
                return;
            }
            let started = Instant::now();
            let value = apollo_engine::engine::user_context::try_collect_assertions();
            if sleep.is_awake_epoch(key.0) {
                *result.lock_recover() = value.map(|value| AssertionSample {
                    key,
                    started,
                    value,
                });
            }
        })
        .map_err(|error| tracing::warn!(%error, "assertions worker unavailable"))
        .ok()?;
        Some(Self {
            lane,
            latest,
            requested: None,
            generation: 0,
        })
    }

    pub(super) fn invalidate(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.requested = None;
    }

    pub(super) fn poll(&mut self, epoch: u64) -> Option<Assertions> {
        let key = (epoch, self.generation);
        let now = Instant::now();
        if self
            .requested
            .is_none_or(|last| now.duration_since(last) >= Duration::from_secs(8))
            && self.lane.try_update(|slot| *slot = Some(key)).is_some()
        {
            self.requested = Some(now);
        }
        let sample = *self.latest.try_lock().ok()?;
        sample.filter(|s| s.fresh(key, now)).map(|s| s.value)
    }
}

pub(super) struct StatusPublisher(Lane<u64>);

impl StatusPublisher {
    pub(super) fn start(state: &SharedState, sleep: SleepNotifier) -> Option<Self> {
        let state = state.clone();
        Lane::spawn("apollo-status-push", move |epoch| {
            if sleep.is_awake_epoch(epoch) {
                super::socket_handler::broadcast_current_status(&state);
            }
        })
        .map(Self)
        .map_err(|error| tracing::warn!(%error, "status push unavailable"))
        .ok()
    }

    pub(super) fn publish(&self, power_epoch: u64) {
        self.0.try_update(|pending| *pending = Some(power_epoch));
    }
}

struct JepaJob {
    generation: u64,
    epoch: u64,
    snapshot: CognitivePersist,
}

pub(super) struct JepaWriter {
    permit: Arc<WritePermit>,
    lane: Lane<Box<JepaJob>>,
    submitted: Option<Instant>,
}

impl JepaWriter {
    pub(super) fn start(path: PathBuf, sleep: SleepNotifier) -> Option<Self> {
        let permit = Arc::new(WritePermit::default());
        let access = Arc::clone(&permit);
        let mut committed = Vec::new();
        let lane = Lane::spawn("apollo-jepa-save", move |job: Box<JepaJob>| {
            let valid =
                || access.current() == Some(job.generation) && sleep.is_awake_epoch(job.epoch);
            if !valid() {
                return;
            }
            let Ok(bytes) = job.snapshot.to_bytes() else {
                tracing::warn!("JEPA checkpoint encoding failed");
                return;
            };
            if bytes == committed || !valid() {
                return;
            }
            match replace_checkpoint(&path, &bytes, valid) {
                Ok(true) => committed = bytes,
                Ok(false) => {}
                Err(error) => tracing::warn!(%error, "JEPA checkpoint not committed"),
            }
        })
        .map_err(|error| tracing::warn!(%error, "JEPA writer unavailable"))
        .ok()?;
        Some(Self {
            permit,
            lane,
            submitted: None,
        })
    }

    pub(super) fn suspend(&self) {
        self.permit.set_allowed(false);
    }

    pub(super) fn submit(&mut self, core: &CognitiveCore, epoch: u64, allowed: bool) {
        self.permit.set_allowed(allowed);
        let Some(generation) = self.permit.current() else {
            return;
        };
        if self
            .submitted
            .is_some_and(|t| t.elapsed() < Duration::from_secs(10))
        {
            return;
        }
        // Only detach the persisted fields. Serialization never locks the live core.
        let job = Box::new(JepaJob {
            generation,
            epoch,
            snapshot: core.checkpoint(),
        });
        if self
            .lane
            .try_update(|pending| pending.replace(job))
            .is_some()
        {
            self.submitted = Some(Instant::now());
        }
    }
}

impl Drop for JepaWriter {
    fn drop(&mut self) {
        self.suspend();
    }
}

fn replace_checkpoint(
    path: &std::path::Path,
    bytes: &[u8],
    valid: impl Fn() -> bool,
) -> std::io::Result<bool> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let tmp = path.with_extension(format!("jepa-{}.tmp", std::process::id()));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    let result = (|| {
        file.write_all(bytes)?;
        drop(file);
        if !valid() {
            return Ok(false);
        }
        std::fs::rename(&tmp, path)?;
        Ok(true)
    })();
    if !matches!(result, Ok(true)) {
        let _ = std::fs::remove_file(tmp);
    }
    result
}

pub(super) struct TailIo {
    checkpoint: Lane<Checkpoint>,
    permit: Arc<CheckpointPermits>,
}

impl TailIo {
    pub(super) fn try_start(
        state: &SharedState,
        metrics_path: PathBuf,
        sleep: SleepNotifier,
    ) -> std::io::Result<Self> {
        let state = state.clone();
        let permit = Arc::new(CheckpointPermits::default());
        let worker_permit = Arc::clone(&permit);
        let checkpoint = Lane::spawn("apollo-tail-checkpoint", move |job: Checkpoint| {
            let awake = || {
                sleep.is_awake_epoch(job.power_epoch)
                    && worker_permit.awake.current() == Some(job.awake)
            };
            let profile_allowed = || {
                job.profile.is_some() && worker_permit.profile.current() == job.profile && awake()
            };
            if let Some(metrics) = job.metrics.as_deref().filter(|_| awake()) {
                write_metrics(&metrics_path, metrics);
            }
            if profile_allowed() {
                let profile = state
                    .policy
                    .lock_recover()
                    .adaptive_governor
                    .user_profile
                    .to_persisted();
                if profile_allowed() {
                    write_json(&state.user_profile_path, &profile, Some(0o600));
                }
            }
        })?;
        Ok(Self { checkpoint, permit })
    }

    /// Called only while awake. The reporter already rate-limits the
    /// mandatory metrics heartbeat separately from optional profile writes.
    pub(super) fn set_persistence_allowed(&self, allowed: bool) {
        self.permit.profile.set_allowed(allowed);
        self.permit.awake.set_allowed(true);
    }

    pub(super) fn suspend(&self) {
        self.permit.awake.set_allowed(false);
        self.permit.profile.set_allowed(false);
    }

    pub(super) fn submit_checkpoint(
        &self,
        metrics: Option<RuntimeMetrics>,
        profile: bool,
        power_epoch: u64,
    ) {
        let Some(awake) = self.permit.awake.current() else {
            return;
        };
        let profile_permit = self.permit.profile.current();
        let profile = profile_permit.filter(|_| profile);
        if metrics.is_none() && profile.is_none() {
            return;
        }
        let metrics = metrics.map(Box::new);
        let superseded = self.checkpoint.try_update(move |pending| {
            let previous = pending.take();
            *pending = Some(Checkpoint {
                awake,
                power_epoch,
                metrics,
                profile,
            });
            let next = pending.as_mut().expect("pending checkpoint");
            if let Some(mut previous) = previous {
                if previous.awake == awake && previous.power_epoch == power_epoch {
                    if next.metrics.is_none() {
                        next.metrics = previous.metrics.take();
                    }
                    if previous.profile == profile_permit {
                        next.profile = profile_permit;
                    }
                }
                return Some(previous);
            }
            None
        });
        drop(superseded);
    }
}

impl Drop for TailIo {
    fn drop(&mut self) {
        self.suspend();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::channel;
    use std::time::Duration;

    #[test]
    fn assertion_receipt_expires_by_acquisition_and_both_epochs() {
        let now = Instant::now();
        let sample = AssertionSample {
            key: (2, 7),
            started: now,
            value: (true, true, false),
        };
        assert!(sample.fresh((2, 7), now + Duration::from_secs(14)));
        assert!(!sample.fresh((2, 7), now + Duration::from_secs(15)));
        assert!(!sample.fresh((4, 7), now));
        assert!(!sample.fresh((2, 8), now));
        assert!(!sample.fresh((2, 7), now - Duration::from_millis(1)));
    }

    #[test]
    fn revoked_checkpoint_cannot_replace_previous_jepa_bytes() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("jepa.json");
        assert!(replace_checkpoint(&path, b"previous", || true).unwrap());
        assert!(!replace_checkpoint(&path, b"stale", || false).unwrap());
        assert_eq!(std::fs::read(&path).unwrap(), b"previous");
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
        let bytes = CognitiveCore::new().checkpoint().to_bytes().unwrap();
        assert!(replace_checkpoint(&path, &bytes, || true).unwrap());
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(CognitiveCore::from_bytes(&std::fs::read(path).unwrap()).is_ok());
    }

    #[test]
    fn busy_lane_coalesces_and_does_not_stop_another_lane() {
        let (started, seen) = channel();
        let (resume, paused) = channel();
        let lane = Lane::spawn("test-busy", move |n| {
            started.send(n).unwrap();
            if n == 1 {
                paused.recv().unwrap();
            }
        })
        .unwrap();
        let (sent, delivered) = channel();
        let independent =
            Lane::spawn("test-independent", move |()| sent.send(()).unwrap()).unwrap();
        let deadline = Duration::from_secs(2);
        submit(&lane, 1);
        assert_eq!(seen.recv_timeout(deadline).unwrap(), 1);
        submit(&lane, 2);
        submit(&lane, 3);
        submit(&independent, ());
        delivered.recv_timeout(deadline).unwrap();
        resume.send(()).unwrap();
        assert_eq!(seen.recv_timeout(deadline).unwrap(), 3);
    }

    fn submit<T: Copy + Send + 'static>(lane: &Lane<T>, value: T) {
        let end = std::time::Instant::now() + Duration::from_secs(2);
        while lane.try_update(|slot| *slot = Some(value)).is_none() {
            assert!(std::time::Instant::now() < end);
            std::thread::yield_now();
        }
    }

    #[test]
    fn protected_awake_heartbeat_does_not_require_profile_permission() {
        fn mailbox<T>() -> Lane<T> {
            Lane(Arc::new((
                Mutex::new(Pending {
                    value: None,
                    closed: false,
                }),
                Condvar::new(),
            )))
        }
        let io = TailIo {
            checkpoint: mailbox(),
            permit: Arc::default(),
        };
        let (mailbox, _) = &*io.checkpoint.0;
        io.set_persistence_allowed(true);
        io.submit_checkpoint(None, true, 0);
        io.set_persistence_allowed(false);
        io.submit_checkpoint(Some(RuntimeMetrics::default()), true, 0);
        let job = mailbox.lock().unwrap().value.take().unwrap();
        assert!(job.metrics.is_some());
        assert!(job.profile.is_none());
        io.submit_checkpoint(None, true, 0);
        assert!(mailbox.lock().unwrap().value.is_none());
        io.suspend();
        io.submit_checkpoint(Some(RuntimeMetrics::default()), true, 0);
        assert!(mailbox.lock().unwrap().value.is_none());
        io.set_persistence_allowed(true);
        assert_ne!(io.permit.awake.current(), Some(job.awake));
        io.submit_checkpoint(None, true, 2);
        io.submit_checkpoint(Some(RuntimeMetrics::default()), false, 2);
        let combined = mailbox.lock().unwrap().value.take().unwrap();
        assert!(combined.metrics.is_some());
        assert!(combined.profile.is_some());
        io.set_persistence_allowed(false);
        io.set_persistence_allowed(true);
        assert_ne!(io.permit.profile.current(), combined.profile);
        assert_eq!(io.permit.awake.current(), Some(combined.awake));
        io.submit_checkpoint(Some(RuntimeMetrics::default()), false, 2);
        io.submit_checkpoint(None, true, 4);
        let resumed = mailbox.lock().unwrap().value.take().unwrap();
        assert!(resumed.metrics.is_none());
        assert_eq!(resumed.power_epoch, 4);
    }

    #[test]
    fn permit_never_revalidates_a_queued_checkpoint_after_recovery() {
        let permit = WritePermit::default();
        assert_eq!(permit.current(), None);
        permit.set_allowed(true);
        let initial = permit.current().unwrap();
        permit.set_allowed(true);
        assert_eq!(permit.current(), Some(initial));
        permit.set_allowed(false);
        assert_eq!(permit.current(), None);
        permit.set_allowed(true);
        assert_ne!(permit.current(), Some(initial));
    }

    #[test]
    fn producer_skips_a_contended_mailbox() {
        let lane = Lane::spawn("test-contended", |()| {}).unwrap();
        let (lock, _) = &*lane.0;
        let guard = lock.lock().unwrap();
        assert!(lane.try_update(|_| ()).is_none());
        drop(guard);
    }
}

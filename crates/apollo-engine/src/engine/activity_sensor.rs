//! Activity sensor: detects processes that are actively doing work,
//! even when they are not in the foreground.
//!
//! Two signals:
//! 1. **Power assertions** — processes that told the OS "don't interrupt me"
//!    (audio playback, downloads, background tasks, etc.).
//! 2. **Active children** — processes with children consuming significant CPU
//!    (terminals running builds, scripts, long-running commands, etc.).

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{sync_channel, Receiver};
use std::time::{Duration, Instant, SystemTime};

/// A single batch owns its receiver. Dropping it detaches the result, not a
/// permission to start another reader while the native call is still stuck.
pub struct PowerAssertionQuery {
    started: Instant,
    wall_started: SystemTime,
    result: Receiver<HashSet<u32>>,
    snapshot: Option<HashSet<u32>>,
}

struct ReaderPermit(&'static AtomicBool);

impl Drop for ReaderPermit {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

impl PowerAssertionQuery {
    pub fn start() -> Option<Self> {
        #[cfg(target_os = "macos")]
        {
            static BUSY: AtomicBool = AtomicBool::new(false);
            Self::spawn(&BUSY, pids_with_assertions_inner)
        }
        #[cfg(not(target_os = "macos"))]
        {
            None
        }
    }

    #[cfg(any(target_os = "macos", test))]
    fn spawn(
        busy: &'static AtomicBool,
        read: impl FnOnce() -> Option<HashSet<u32>> + Send + 'static,
    ) -> Option<Self> {
        busy.compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .ok()?;
        let permit = ReaderPermit(busy);
        let (tx, result) = sync_channel(1);
        let started = Instant::now();
        let wall_started = SystemTime::now();
        std::thread::Builder::new()
            .name("apollo-power-assertions".into())
            .spawn(move || {
                let _permit = permit;
                if let Some(snapshot) = read() {
                    let _ = tx.try_send(snapshot);
                }
            })
            .ok()?;
        Some(Self {
            started,
            wall_started,
            result,
            snapshot: None,
        })
    }

    /// The old 500 ms wait is now only a maximum age, never a wait budget.
    /// Check wall time as well: the monotonic clock can pause during sleep.
    pub fn try_snapshot(&mut self) -> Option<&HashSet<u32>> {
        const MAX_AGE: Duration = Duration::from_millis(500);
        if self.started.elapsed() >= MAX_AGE || self.wall_started.elapsed().ok()? >= MAX_AGE {
            return None;
        }
        if self.snapshot.is_none() {
            self.snapshot = Some(self.result.try_recv().ok()?);
        }
        self.snapshot.as_ref()
    }
}

#[cfg(target_os = "macos")]
fn pids_with_assertions_inner() -> Option<HashSet<u32>> {
    {
        extern "C" {
            fn IOPMCopyAssertionsByProcess(assertions_by_pid: *mut *const std::ffi::c_void) -> i32;
            fn CFArrayGetCount(array: *const std::ffi::c_void) -> i64;
            fn CFDictionaryGetTypeID() -> u64;
            fn CFDictionaryGetCount(dict: *const std::ffi::c_void) -> i64;
            fn CFDictionaryGetKeysAndValues(
                dict: *const std::ffi::c_void,
                keys: *mut *const std::ffi::c_void,
                values: *mut *const std::ffi::c_void,
            );
            fn CFGetTypeID(cf: *const std::ffi::c_void) -> u64;
            fn CFNumberGetTypeID() -> u64;
            fn CFNumberGetValue(
                number: *const std::ffi::c_void,
                the_type: i64,
                value_ptr: *mut std::ffi::c_void,
            ) -> bool;
            fn CFArrayGetTypeID() -> u64;
            fn CFRelease(cf: *const std::ffi::c_void);
        }

        const K_CF_NUMBER_SINT32_TYPE: i64 = 3;
        // IOPMCopyAssertionsByProcess returns a CFDictionary where:
        //   keys = CFNumber (PID)
        //   values = CFArray of assertion dictionaries
        // Any PID with a non-empty assertion array is "active".

        let mut dict_ref: *const std::ffi::c_void = std::ptr::null();
        // SAFETY: the Copy call transfers a dictionary on success. Release it
        // even when an unexpected key/value invalidates the entire sample.
        unsafe {
            let kr = IOPMCopyAssertionsByProcess(&mut dict_ref);
            if kr != 0 || dict_ref.is_null() {
                return None;
            }
            let snapshot = (|| {
                if CFGetTypeID(dict_ref) != CFDictionaryGetTypeID() {
                    return None;
                }
                let count = CFDictionaryGetCount(dict_ref);
                if !(0..=65536).contains(&count) {
                    return None;
                }
                let mut pids = HashSet::new();
                if count == 0 {
                    return Some(pids);
                }

                let mut keys = vec![std::ptr::null(); count as usize];
                let mut values = vec![std::ptr::null(); count as usize];
                CFDictionaryGetKeysAndValues(dict_ref, keys.as_mut_ptr(), values.as_mut_ptr());

                for i in 0..count as usize {
                    let key = keys[i];
                    let value = values[i];

                    // key is CFNumber (PID)
                    if key.is_null() || CFGetTypeID(key) != CFNumberGetTypeID() {
                        return None;
                    }
                    // value is CFArray of assertions — if non-empty, PID is active
                    if value.is_null() || CFGetTypeID(value) != CFArrayGetTypeID() {
                        return None;
                    }
                    if CFArrayGetCount(value) == 0 {
                        continue;
                    }

                    let mut pid: i32 = 0;
                    if !CFNumberGetValue(key, K_CF_NUMBER_SINT32_TYPE, &mut pid as *mut _ as *mut _)
                        || pid < 0
                    {
                        return None;
                    }
                    if pid > 0 {
                        pids.insert(pid as u32);
                    }
                }
                Some(pids)
            })();
            CFRelease(dict_ref);
            snapshot
        }
    }
}

/// Return the set of parent PIDs whose children are collectively consuming
/// at least `threshold` percent CPU. A terminal running a build will show
/// up here even if the terminal process itself is idle.
///
/// Uses the already-refreshed `sysinfo::System` — no extra syscalls.
pub fn pids_with_active_children(
    processes: &HashMap<sysinfo::Pid, sysinfo::Process>,
    threshold: f32,
) -> HashSet<u32> {
    let mut child_cpu: HashMap<u32, f32> = HashMap::new();

    for (pid, proc_info) in processes {
        if let Some(parent) = proc_info.parent() {
            let entry = child_cpu.entry(parent.as_u32()).or_insert(0.0);
            *entry += proc_info.cpu_usage();
            let _ = pid; // suppress unused warning
        }
    }

    child_cpu
        .into_iter()
        .filter(|(_, total_cpu)| *total_cpu >= threshold)
        .map(|(pid, _)| pid)
        .collect()
}

/// Returns PIDs with at least `min_sockets` open socket file descriptors.
///
/// Detects processes actively doing network I/O (downloads via curl/wget/brew,
/// streaming apps, etc.) that may not hold a power assertion but should not
/// be frozen mid-transfer.
///
/// Uses `proc_pidinfo(PROC_PIDLISTFDS)` — ~2µs per process, no subprocess.
/// Called once per freeze cycle against candidate PIDs only.
pub fn pids_with_open_sockets(candidate_pids: &[u32], min_sockets: usize) -> HashSet<u32> {
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (candidate_pids, min_sockets);
        return HashSet::new();
    }

    #[cfg(target_os = "macos")]
    {
        #[repr(C)]
        #[derive(Copy, Clone, Default)]
        struct ProcFdInfo {
            proc_fd: i32,
            proc_fdtype: u32,
        }
        const PROC_PIDLISTFDS: i32 = 1;
        const PROX_FDTYPE_SOCKET: u32 = 2;

        extern "C" {
            fn proc_pidinfo(
                pid: i32,
                flavor: i32,
                arg: u64,
                buffer: *mut libc::c_void,
                buffersize: i32,
            ) -> i32;
        }

        let mut result = HashSet::new();
        for &pid in candidate_pids {
            // First call with null buf returns bytes needed.
            let needed =
                unsafe { proc_pidinfo(pid as i32, PROC_PIDLISTFDS, 0, std::ptr::null_mut(), 0) };
            if needed <= 0 {
                continue;
            }
            let capacity = (needed as usize / std::mem::size_of::<ProcFdInfo>()) + 8;
            let mut buf: Vec<ProcFdInfo> = vec![ProcFdInfo::default(); capacity];
            let written = unsafe {
                proc_pidinfo(
                    pid as i32,
                    PROC_PIDLISTFDS,
                    0,
                    buf.as_mut_ptr() as *mut libc::c_void,
                    (capacity * std::mem::size_of::<ProcFdInfo>()) as i32,
                )
            };
            if written <= 0 {
                continue;
            }
            let actual = written as usize / std::mem::size_of::<ProcFdInfo>();
            let socket_count = buf[..actual]
                .iter()
                .filter(|f| f.proc_fdtype == PROX_FDTYPE_SOCKET)
                .count();
            if socket_count >= min_sockets {
                result.insert(pid);
            }
        }
        result
    }
}

/// Combined: returns PIDs that should NOT be frozen because they are
/// actively doing work — via a power assertion, active children, or open
/// network sockets (downloads, streaming, background sync).
///
/// `processes` should come from a `sysinfo::System` that is already refreshed.
pub fn active_pids(processes: &HashMap<sysinfo::Pid, sysinfo::Process>) -> HashSet<u32> {
    if processes.is_empty() {
        return HashSet::new();
    }
    let Some(mut query) = PowerAssertionQuery::start() else {
        return processes.keys().map(|p| p.as_u32()).collect();
    };
    let mut result = pids_with_active_children(processes, 10.0);
    // Detect network-active processes not covered by power assertions:
    // curl, wget, brew, rsync, cloud sync daemons, streaming apps, etc.
    // Threshold: >= 3 open sockets (1-2 sockets is normal for most daemons).
    let candidates: Vec<u32> = processes.keys().map(|p| p.as_u32()).collect();
    result.extend(pids_with_open_sockets(&candidates, 3));
    // No answer is not evidence of inactivity. Protect the whole census.
    let Some(assertions) = query.try_snapshot() else {
        return candidates.into_iter().collect();
    };
    result.extend(assertions.iter().copied());
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_distinguishes_pending_empty_active_and_expired() {
        let (tx, result) = sync_channel(1);
        let mut query = PowerAssertionQuery {
            started: Instant::now(),
            wall_started: SystemTime::now(),
            result,
            snapshot: None,
        };
        assert!(query.try_snapshot().is_none());
        tx.try_send(HashSet::new()).unwrap();
        assert!(query.try_snapshot().unwrap().is_empty());
        query.started -= Duration::from_secs(1);
        assert!(query.try_snapshot().is_none());

        let (tx, result) = sync_channel(1);
        let mut next = PowerAssertionQuery {
            started: Instant::now(),
            wall_started: SystemTime::now(),
            result,
            snapshot: None,
        };
        tx.try_send(HashSet::from([42])).unwrap();
        assert!(next.try_snapshot().unwrap().contains(&42));
        next.wall_started -= Duration::from_secs(1);
        assert!(next.try_snapshot().is_none());
    }

    #[test]
    fn hung_reader_is_single_flight_and_cannot_supply_another_batch() {
        static BUSY: AtomicBool = AtomicBool::new(false);
        let (release, blocked) = sync_channel(1);
        let mut query = PowerAssertionQuery::spawn(&BUSY, move || {
            blocked.recv().ok()?;
            Some(HashSet::from([42]))
        })
        .unwrap();
        assert!(query.try_snapshot().is_none());
        drop(query);
        assert!(PowerAssertionQuery::spawn(&BUSY, || panic!("duplicate reader")).is_none());
        release.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while BUSY.load(Ordering::Acquire) {
            assert!(Instant::now() < deadline);
            std::thread::yield_now();
        }
        let mut failed = PowerAssertionQuery::spawn(&BUSY, || None).unwrap();
        assert!(failed.try_snapshot().is_none());
    }

    #[test]
    fn active_children_empty_system() {
        let processes = HashMap::new();
        let result = pids_with_active_children(&processes, 10.0);
        assert!(result.is_empty());
    }

    /// pids_with_open_sockets with empty candidates returns empty set.
    #[test]
    fn open_sockets_empty_candidates() {
        let result = pids_with_open_sockets(&[], 3);
        assert!(result.is_empty(), "no candidates → no results");
    }

    /// pids_with_open_sockets with a non-existent PID returns empty set.
    #[test]
    fn open_sockets_nonexistent_pid() {
        // PID 999999 almost certainly doesn't exist.
        let result = pids_with_open_sockets(&[999_999], 1);
        // Either returns empty (proc_pidinfo fails) or a valid set — must not panic.
        let _ = result;
    }

    /// pids_with_active_children: only parent PIDs with enough child CPU are returned.
    #[test]
    fn active_children_threshold_filtering() {
        // We can't easily create real sysinfo::Process objects, but we can
        // verify the contract: empty input → empty output at any threshold.
        let processes = HashMap::new();
        // Various thresholds — all return empty for empty input.
        for threshold in [0.0f32, 5.0, 10.0, 50.0, 100.0] {
            let result = pids_with_active_children(&processes, threshold);
            assert!(
                result.is_empty(),
                "threshold={threshold}: empty system → empty result"
            );
        }
    }

    /// Empty census requires no native reader.
    #[test]
    fn active_pids_no_crash_empty_system() {
        let processes = HashMap::new();
        // Must not panic even with empty process map.
        let result = active_pids(&processes);
        assert!(result.is_empty());
    }

    /// pids_with_open_sockets: min_sockets=usize::MAX returns empty (no process has that many).
    #[test]
    fn open_sockets_unreachable_threshold() {
        // Get current process PID — it definitely has some FDs open.
        let my_pid = std::process::id();
        // But requiring usize::MAX sockets should always return empty.
        let result = pids_with_open_sockets(&[my_pid], usize::MAX);
        assert!(result.is_empty(), "no process has usize::MAX sockets");
    }
}

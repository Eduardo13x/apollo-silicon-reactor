//! File Cache Warmer — pre-read executables into the buffer cache.
//!
//! When Apollo's Markov chain predicts an app switch, the predicted process
//! is unfrozen (SIGCONT) and its jetsam priority is boosted.  However, if
//! the process has been frozen for a while under memory pressure, its
//! **file-backed code pages** (executable + shared libraries) may have been
//! evicted from the buffer cache.  When the process resumes, each code page
//! triggers a page fault → SSD read → ~100μs per page, adding hundreds of
//! milliseconds of perceived latency on app switch.
//!
//! This module eliminates that latency by pre-reading the app's executable
//! file into the buffer cache before the user switches.  The kernel caches
//! the file pages, so when the process accesses them, they're already in RAM.
//!
//! On macOS, `fcntl(F_RDADVISE)` provides asynchronous advisory prefetch
//! that tells the kernel to read a file range without blocking the caller.
//!
//! ## References
//!
//! - Cao et al. 1994, "Implementation and Performance of Integrated
//!   Application-Controlled File Caching, Prefetching, and Disk Scheduling"
//! - Chang & Gibson 1999, "Automatic I/O Hint Generation through
//!   Speculative Execution"
//! - Apple `fcntl(2)` man page — `F_RDADVISE` advisory read

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Instant;

/// Maximum total advisory bytes for one prediction, including all helper binaries.
const MAX_PREFETCH_BYTES: u64 = 64 * 1024 * 1024;

/// Minimum interval between warming the same PID (avoid redundant reads).
const MIN_WARM_INTERVAL_SECS: u64 = 30;

/// macOS `F_RDADVISE` command for `fcntl`.
#[cfg(target_os = "macos")]
const F_RDADVISE: libc::c_int = 44;

/// `struct radvisory` for `fcntl(F_RDADVISE)`.
#[cfg(target_os = "macos")]
#[repr(C)]
struct Radvisory {
    ra_offset: libc::off_t,
    ra_count: libc::c_int,
}

/// Get the executable path for a PID via `proc_pidpath()`.
fn pid_exe_path(pid: u32) -> Option<PathBuf> {
    let mut buf = vec![0u8; libc::PATH_MAX as usize];
    let ret = unsafe {
        // proc_pidpath is declared in mach_qos.rs but we call it directly
        // from libproc (linked by default on macOS).
        extern "C" {
            fn proc_pidpath(pid: libc::pid_t, buffer: *mut u8, buffersize: u32) -> libc::c_int;
        }
        proc_pidpath(pid as libc::pid_t, buf.as_mut_ptr(), buf.len() as u32)
    };
    if ret <= 0 {
        return None;
    }
    let path = std::str::from_utf8(&buf[..ret as usize]).ok()?;
    Some(PathBuf::from(path))
}

/// Pre-read a file into the buffer cache using `fcntl(F_RDADVISE)`.
///
/// Submit an advisory request only. A rejected hint must not turn into
/// synchronous file reads on the daemon's decision thread.
#[cfg(target_os = "macos")]
fn advise_prefetch(path: &std::path::Path, max_bytes: u64) -> std::io::Result<u64> {
    use std::os::unix::io::AsRawFd;

    use std::os::unix::fs::OpenOptionsExt;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(std::io::ErrorKind::InvalidInput.into());
    }
    let prefetch_size = metadata.len().min(max_bytes);
    if prefetch_size == 0 {
        return Ok(0);
    }

    // Try F_RDADVISE first (async, non-blocking).
    let advisory = Radvisory {
        ra_offset: 0,
        ra_count: prefetch_size as libc::c_int,
    };
    let ret = unsafe { libc::fcntl(file.as_raw_fd(), F_RDADVISE, &advisory as *const Radvisory) };

    if ret == 0 {
        return Ok(prefetch_size);
    }

    Err(std::io::Error::last_os_error())
}

#[cfg(not(target_os = "macos"))]
fn advise_prefetch(_path: &std::path::Path, _max_bytes: u64) -> std::io::Result<u64> {
    Ok(0)
}

/// Tracks recently warmed executable paths to avoid redundant prefetches.
pub struct CacheWarmer {
    /// Executable path → last warm time. Chromium/Electron helpers often use
    /// the same binary under many PIDs; path-level dedup avoids issuing the
    /// same F_RDADVISE once per member of a predicted app coalition.
    last_warmed: HashMap<PathBuf, Instant>,
}

impl Default for CacheWarmer {
    fn default() -> Self {
        Self::new()
    }
}

impl CacheWarmer {
    pub fn new() -> Self {
        Self {
            last_warmed: HashMap::new(),
        }
    }

    /// Pre-warm the file cache for a process's executable.
    ///
    /// Returns bytes accepted for advisory prefetch, not measured resident bytes.
    /// Skips if the same executable path was warmed less than
    /// `MIN_WARM_INTERVAL_SECS` ago, even through another helper PID.
    pub fn warm_pid(&mut self, pid: u32) -> u64 {
        self.warm_coalition_member(pid, 0)
    }

    /// `already_advised` is cumulative across this prediction, not per PID.
    pub fn warm_coalition_member(&mut self, pid: u32, already_advised: u64) -> u64 {
        let remaining = MAX_PREFETCH_BYTES.saturating_sub(already_advised);
        if remaining == 0 {
            return 0;
        }
        let Some(exe_path) = pid_exe_path(pid) else {
            return 0;
        };

        // Dedup: skip if recently warmed.
        let now = Instant::now();
        if let Some(&last) = self.last_warmed.get(&exe_path) {
            if now.duration_since(last).as_secs() < MIN_WARM_INTERVAL_SECS {
                return 0;
            }
        }

        match advise_prefetch(&exe_path, remaining) {
            Ok(bytes) if bytes > 0 => {
                self.last_warmed.insert(exe_path, now);
                bytes
            }
            _ => 0,
        }
    }

    /// Clean up entries for PIDs that no longer exist.
    /// Call periodically to prevent unbounded growth.
    pub fn gc(&mut self) {
        let now = Instant::now();
        self.last_warmed
            .retain(|_, last| now.duration_since(*last).as_secs() < 300);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "macos")]
    #[test]
    fn system_fluidity_coalition_budget_is_shared_without_poisoning_dedup() {
        let mut warmer = CacheWarmer::new();
        let pid = std::process::id();
        for spent in [MAX_PREFETCH_BYTES, u64::MAX] {
            assert_eq!(warmer.warm_coalition_member(pid, spent), 0);
        }
        assert_eq!(
            warmer.warm_coalition_member(pid, MAX_PREFETCH_BYTES - 4096),
            4096
        );
        assert_eq!(warmer.warm_pid(pid), 0);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn system_fluidity_no_fallback_reads_on_non_regular_files() {
        assert!(advise_prefetch(std::path::Path::new("/dev/zero"), 4096).is_err());
    }

    #[test]
    fn pid_exe_path_self() {
        // Our own PID should have a valid exe path.
        let pid = std::process::id();
        let path = pid_exe_path(pid);
        assert!(path.is_some(), "should resolve own exe path");
        let path = path.unwrap();
        assert!(path.exists(), "exe path should exist: {path:?}");
    }

    #[test]
    fn pid_exe_path_invalid() {
        // PID 0 (kernel) should fail gracefully.
        let path = pid_exe_path(0);
        // May or may not return a path depending on permissions.
        // The important thing is it doesn't crash.
        let _ = path;
    }

    #[test]
    fn warmer_dedup() {
        let mut warmer = CacheWarmer::new();

        // First warm should work (returns bytes or 0 if no such PID).
        let pid = std::process::id();
        let first = warmer.warm_pid(pid);

        // Second warm within MIN_WARM_INTERVAL_SECS should be skipped.
        let second = warmer.warm_pid(pid);
        assert_eq!(second, 0, "should skip duplicate warm");

        // But first should have done something (our own exe exists).
        assert!(first > 0, "should have prefetched own exe");
    }

    #[test]
    fn warmer_gc() {
        let mut warmer = CacheWarmer::new();
        let path = PathBuf::from("/tmp/apollo-cache-warmer-test");
        warmer.last_warmed.insert(path.clone(), Instant::now());
        warmer.gc();
        // Recent entry should survive GC.
        assert!(warmer.last_warmed.contains_key(&path));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn advise_prefetch_self_exe() {
        let pid = std::process::id();
        let path = pid_exe_path(pid).unwrap();
        let bytes = advise_prefetch(&path, MAX_PREFETCH_BYTES).unwrap();
        assert!(bytes > 0, "should prefetch at least some bytes");
    }
}

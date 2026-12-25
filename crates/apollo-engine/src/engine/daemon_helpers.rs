//! Daemon Helpers — pure functions extracted from apollo-optimizerd.rs.
//!
//! These helpers have no dependency on SharedState and can be tested independently.
//! Includes: path resolution, persistence I/O, freeze logic, policy seeding.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Child;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender, TryRecvError, TrySendError};
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::engine::continuity::{
    ActionRisk, AuthorityPurpose, ContinuityGuardian, ContinuityIdentity, DirectActionTarget,
    PurgeAuthority,
};
use crate::engine::decision_ledger::{
    ActuatorDecisionEvent, ActuatorDecisionOutcome, CycleDecisionEvents,
};
use crate::engine::installation_identity::InstallationId;
use crate::engine::policy_store::{
    append_jsonl, write_json, write_json_transactional, LearnedPolicy,
};
use crate::engine::power_management::PowerManager;
use crate::engine::process_identity::ProcessIdentity;
use crate::engine::profile_governor::{GovernorPersisted, ProfileGovernor};
use crate::engine::survival_evolution::{
    sanitize_persisted_json, sanitize_persisted_state, SurvivalEvolutionPersisted,
    MAX_PERSISTED_STATE_BYTES,
};
use crate::engine::types::{
    FreezeSource, FrozenEntry, FrozenPidEntry, FrozenStatePersisted, HardPath, OptimizationProfile,
    ProfileTransition, RuntimeMetrics,
};

// ── Constants ───────────────────────────────────────────────────────────────

pub const FREEZE_TTL_SECS: i64 = 3 * 60;
pub const ASYNC_COMMAND_QUEUE_CAPACITY: usize = 32;
const ASYNC_COMMAND_PENDING_CAPACITY: usize = ASYNC_COMMAND_QUEUE_CAPACITY * 2 + 1;
const SURVIVAL_CHECKPOINT_CHANNEL_CAPACITY: usize = 1;

/// Seed policy embedded at compile time — guarantees Brave, Claude, Warp, etc.
/// are always in interactive_patterns even on fresh installs or corrupt disk policy.
static SEED_POLICY: &str = include_str!("../../policy_clean.json");

// ── Path Functions ──────────────────────────────────────────────────────────
// Root paths: /var/lib/apollo/ or /var/run/
// Non-root paths: /tmp/

fn is_root() -> bool {
    let euid = unsafe { libc::geteuid() };
    euid == 0
}

pub fn socket_path() -> &'static str {
    static CACHED: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    CACHED.get_or_init(|| {
        std::env::var("APOLLO_SOCKET_PATH").unwrap_or_else(|_| {
            if is_root() {
                "/var/run/apollo-optimizer.sock".to_string()
            } else {
                "/tmp/apollo-optimizer.sock".to_string()
            }
        })
    })
}

/// The commit this binary was built from, or `"unknown"` outside a git
/// checkout.
///
/// Baked in by `apollo-engine`'s build script, which is why this accessor
/// exists at all: `env!` resolves against the crate whose `build.rs` emitted
/// the variable, so the daemon — a separate crate — cannot read it directly.
///
/// Added 2026-08-23. Nothing published let anyone tell which commit a running
/// daemon came from. `strings` finds no marker, and the fields a change adds
/// are usually plain struct members that leave no literal in the binary, so
/// verifying a deploy meant inferring provenance from file timestamps. It got
/// worse than that: `apollo-deploy-gate.sh` runs `codesign --force --sign -`
/// on each candidate before installing, so the installed binary does not even
/// hash-match the one that was built.
pub const fn build_commit() -> &'static str {
    match option_env!("APOLLO_BUILD_COMMIT") {
        Some(c) => c,
        None => "unknown",
    }
}

pub fn kill_switch_path() -> &'static str {
    static CACHED: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    CACHED.get_or_init(|| {
        std::env::var("APOLLO_KILL_SWITCH_PATH").unwrap_or_else(|_| {
            if is_root() {
                "/var/run/apollo.disable".to_string()
            } else {
                "/tmp/apollo.disable".to_string()
            }
        })
    })
}

/// Explicit opt-in for the paired Microexperiment Lab. Absent by default, so
/// the lab stays in its diagnostic Shadow phase unless the operator creates the
/// file. It is the mirror image of the kill switch: presence enables, absence
/// abstains.
pub fn experiments_opt_in_path() -> &'static str {
    static CACHED: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    CACHED.get_or_init(|| {
        std::env::var("APOLLO_EXPERIMENTS_OPT_IN_PATH").unwrap_or_else(|_| {
            if is_root() {
                "/var/lib/apollo/experiments.enable".to_string()
            } else {
                "/tmp/apollo-experiments.enable".to_string()
            }
        })
    })
}

pub fn journal_path() -> &'static str {
    if is_root() {
        "/var/lib/apollo/journal.jsonl"
    } else {
        "/tmp/apollo-journal.jsonl"
    }
}

pub fn policy_audit_path() -> &'static str {
    if is_root() {
        "/var/lib/apollo/policy_audit.jsonl"
    } else {
        "/tmp/apollo-policy_audit.jsonl"
    }
}

pub fn audit_log_path() -> &'static str {
    if is_root() {
        "/var/lib/apollo/deep_scan_audit.jsonl"
    } else {
        "/tmp/apollo-deep_scan_audit.jsonl"
    }
}

pub fn metrics_path() -> &'static str {
    if is_root() {
        "/var/lib/apollo/runtime_metrics.json"
    } else {
        "/tmp/apollo-runtime_metrics.json"
    }
}

/// Dedicated checkpoint path for bounded Survival Evolution history. The
/// runtime owns all asynchronous writes; callers never persist from a cycle.
pub fn rsi_state_path() -> &'static str {
    static CACHED: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    CACHED.get_or_init(|| {
        std::env::var("APOLLO_RSI_STATE_PATH").unwrap_or_else(|_| {
            if is_root() {
                "/var/lib/apollo/rsi_state.json".to_string()
            } else {
                "/tmp/apollo-rsi_state.json".to_string()
            }
        })
    })
}

pub fn foundry_state_path() -> &'static str {
    static CACHED: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    CACHED.get_or_init(|| {
        std::env::var("APOLLO_FOUNDRY_STATE_PATH").unwrap_or_else(|_| {
            if is_root() {
                "/var/lib/apollo/self_improvement_foundry.json".to_string()
            } else {
                "/tmp/apollo-self_improvement_foundry.json".to_string()
            }
        })
    })
}

pub fn jepa_state_path() -> &'static str {
    static CACHED: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    CACHED.get_or_init(|| {
        std::env::var("APOLLO_JEPA_STATE_PATH").unwrap_or_else(|_| {
            if is_root() {
                "/var/lib/apollo/jepa_state.json".to_string()
            } else {
                "/tmp/apollo-jepa_state.json".to_string()
            }
        })
    })
}

pub fn survival_evolution_path() -> &'static str {
    static CACHED: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    CACHED.get_or_init(|| {
        std::env::var("APOLLO_SURVIVAL_EVOLUTION_PATH").unwrap_or_else(|_| {
            if is_root() {
                "/var/lib/apollo/survival_evolution.json".to_string()
            } else {
                "/tmp/apollo-survival_evolution.json".to_string()
            }
        })
    })
}

pub fn survival_evolution_previous_path(path: &Path) -> PathBuf {
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("survival_evolution.json");
    path.with_file_name(format!("{file_name}.previous"))
}

fn read_survival_evolution_checkpoint(path: &Path) -> Option<SurvivalEvolutionPersisted> {
    HardPath::verify_no_symlink(path).ok()?;
    let metadata = fs::symlink_metadata(path).ok()?;
    if !metadata.file_type().is_file() || metadata.len() > MAX_PERSISTED_STATE_BYTES as u64 {
        return None;
    }
    let mut file = fs::File::open(path).ok()?;
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    std::io::Read::by_ref(&mut file)
        .take(MAX_PERSISTED_STATE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() > MAX_PERSISTED_STATE_BYTES {
        return None;
    }
    sanitize_persisted_json(&bytes).ok()
}

pub fn load_survival_evolution_state(
    path: &Path,
    origin: InstallationId,
    capability_revision: u64,
    context_schema_version: u16,
) -> SurvivalEvolutionPersisted {
    for candidate in [path.to_path_buf(), survival_evolution_previous_path(path)] {
        if let Some(mut state) = read_survival_evolution_checkpoint(&candidate) {
            state.retain_authority_for(origin, capability_revision, context_schema_version);
            return state;
        }
    }
    SurvivalEvolutionPersisted::default()
}

enum SurvivalCheckpointCommand {
    Checkpoint(SurvivalEvolutionPersisted),
    Flush(SurvivalEvolutionPersisted, Sender<bool>),
}

/// Dedicated bounded writer for Survival Evolution history. Checkpoints are
/// best-effort and never block the daemon's observation path; shutdown uses
/// `flush` to wait for one final transactional write.
/// The writer's single slot, held.
///
/// Exists so backpressure can be discovered before the expensive part rather
/// than after it. Releasing on drop is the point: a caller that reserves and
/// then returns early - because the state turned out clean, or a guard
/// refused - must not leave the writer permanently marked busy.
pub struct CheckpointReservation<'a> {
    writer: &'a SurvivalEvolutionWriter,
    consumed: bool,
}

impl CheckpointReservation<'_> {
    /// Compact and hand the state to the writer thread. Consumes the
    /// reservation either way: the slot now belongs to the worker, which
    /// clears it when the write finishes.
    pub fn submit(mut self, state: SurvivalEvolutionPersisted) -> bool {
        let Ok(state) = compact_survival_checkpoint(state) else {
            self.writer.failures.fetch_add(1, Ordering::Relaxed);
            return false;
        };
        match self
            .writer
            .sender
            .try_send(SurvivalCheckpointCommand::Checkpoint(state))
        {
            Ok(()) => {
                self.consumed = true;
                true
            }
            Err(_) => {
                self.writer.dropped.fetch_add(1, Ordering::Relaxed);
                false
            }
        }
    }
}

impl Drop for CheckpointReservation<'_> {
    fn drop(&mut self) {
        if !self.consumed {
            self.writer
                .pending
                .store(false, std::sync::atomic::Ordering::Release);
        }
    }
}

pub struct SurvivalEvolutionWriter {
    sender: SyncSender<SurvivalCheckpointCommand>,
    pending: std::sync::Arc<std::sync::atomic::AtomicBool>,
    dropped: std::sync::Arc<AtomicU64>,
    failures: std::sync::Arc<AtomicU64>,
}

impl SurvivalEvolutionWriter {
    pub fn new(path: PathBuf) -> Self {
        let (sender, receiver) = mpsc::sync_channel(SURVIVAL_CHECKPOINT_CHANNEL_CAPACITY);
        let pending = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let dropped = std::sync::Arc::new(AtomicU64::new(0));
        let failures = std::sync::Arc::new(AtomicU64::new(0));
        let worker_pending = std::sync::Arc::clone(&pending);
        let worker_failures = std::sync::Arc::clone(&failures);
        std::thread::Builder::new()
            .name("apollo-survival-checkpoint".to_string())
            .spawn(move || {
                while let Ok(command) = receiver.recv() {
                    match command {
                        SurvivalCheckpointCommand::Checkpoint(state) => {
                            if !write_survival_evolution_checkpoint(&path, &state) {
                                worker_failures.fetch_add(1, Ordering::Relaxed);
                            }
                            worker_pending.store(false, Ordering::Release);
                        }
                        SurvivalCheckpointCommand::Flush(state, acknowledge) => {
                            let success = write_survival_evolution_checkpoint(&path, &state);
                            if !success {
                                worker_failures.fetch_add(1, Ordering::Relaxed);
                            }
                            let _ = acknowledge.send(success);
                        }
                    }
                }
            })
            .expect("failed to spawn survival checkpoint writer");
        Self {
            sender,
            pending,
            dropped,
            failures,
        }
    }

    /// Claim the writer's one slot *before* building what would fill it.
    ///
    /// `try_submit` compacted first and asked afterwards, so on every dirty
    /// cycle where the writer was still working the daemon paid for a full
    /// clone of the persisted state plus a compaction and then threw both
    /// away. That is the most expensive thing the cycle does with a result it
    /// has already decided to discard.
    ///
    /// The reservation releases the slot if it is dropped without being used,
    /// so an early return between reserving and submitting cannot wedge the
    /// writer shut.
    pub fn try_reserve_checkpoint(&self) -> Option<CheckpointReservation<'_>> {
        if self.pending.swap(true, std::sync::atomic::Ordering::AcqRel) {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            return None;
        }
        Some(CheckpointReservation {
            writer: self,
            consumed: false,
        })
    }

    pub fn try_submit(&self, state: SurvivalEvolutionPersisted) -> bool {
        let Some(reservation) = self.try_reserve_checkpoint() else {
            return false;
        };
        reservation.submit(state)
    }

    pub fn flush(&self, state: SurvivalEvolutionPersisted, timeout: Duration) -> bool {
        let Ok(state) = compact_survival_checkpoint(state) else {
            self.failures.fetch_add(1, Ordering::Relaxed);
            return false;
        };
        let started = std::time::Instant::now();
        let (acknowledge, result) = mpsc::channel();
        let mut command = Some(SurvivalCheckpointCommand::Flush(state, acknowledge));
        loop {
            match self
                .sender
                .try_send(command.take().expect("flush command retained"))
            {
                Ok(()) => break,
                Err(TrySendError::Full(returned)) => {
                    command = Some(returned);
                    if started.elapsed() >= timeout {
                        self.dropped.fetch_add(1, Ordering::Relaxed);
                        return false;
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(TrySendError::Disconnected(_)) => {
                    self.failures.fetch_add(1, Ordering::Relaxed);
                    return false;
                }
            }
        }
        let remaining = timeout.checked_sub(started.elapsed()).unwrap_or_default();
        let success = result.recv_timeout(remaining).unwrap_or(false);
        if !success {
            self.failures.fetch_add(1, Ordering::Relaxed);
        }
        success
    }

    pub fn dropped_total(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    pub fn failure_total(&self) -> u64 {
        self.failures.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    fn paused_for_test(path: PathBuf) -> (Self, Receiver<SurvivalCheckpointCommand>) {
        let _ = path;
        let (sender, receiver) = mpsc::sync_channel(SURVIVAL_CHECKPOINT_CHANNEL_CAPACITY);
        (
            Self {
                sender,
                pending: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
                dropped: std::sync::Arc::new(AtomicU64::new(0)),
                failures: std::sync::Arc::new(AtomicU64::new(0)),
            },
            receiver,
        )
    }
}

fn compact_survival_checkpoint(
    state: SurvivalEvolutionPersisted,
) -> Result<SurvivalEvolutionPersisted, ()> {
    let state = sanitize_persisted_state(state).map_err(|_| ())?;
    let fits = serde_json::to_vec_pretty(&state)
        .map(|bytes| bytes.len() <= MAX_PERSISTED_STATE_BYTES)
        .unwrap_or(false);
    fits.then_some(state).ok_or(())
}

fn write_survival_evolution_checkpoint(path: &Path, state: &SurvivalEvolutionPersisted) -> bool {
    let Ok(state) = compact_survival_checkpoint(state.clone()) else {
        return false;
    };
    write_json_transactional(path, &state, Some(0o600)).is_ok()
}

pub fn reflex_state_path() -> &'static str {
    static CACHED: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    CACHED.get_or_init(|| {
        std::env::var("APOLLO_REFLEX_STATE_PATH").unwrap_or_else(|_| {
            if is_root() {
                "/var/lib/apollo/reflex_state.json".to_string()
            } else {
                "/tmp/apollo-reflex_state.json".to_string()
            }
        })
    })
}

pub fn adaptive_stutter_path() -> &'static str {
    static CACHED: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    CACHED.get_or_init(|| {
        std::env::var("APOLLO_ADAPTIVE_STUTTER_PATH").unwrap_or_else(|_| {
            if is_root() {
                "/var/lib/apollo/adaptive_stutter_envelope.json".to_string()
            } else {
                "/tmp/apollo-adaptive_stutter_envelope.json".to_string()
            }
        })
    })
}

/// Per-cycle telemetry archive (Phase 1.5a — MLP router unblock).
/// Distinct file from `runtime_metrics.json` (which is the current snapshot).
/// Mirrors the root-vs-non-root split of every other state file.
pub fn metrics_history_path() -> &'static str {
    if is_root() {
        "/var/lib/apollo/runtime_metrics_history.jsonl"
    } else {
        "/tmp/apollo-runtime_metrics_history.jsonl"
    }
}

pub fn governor_state_path() -> &'static str {
    if is_root() {
        "/var/lib/apollo/governor_state.json"
    } else {
        "/tmp/apollo-governor_state.json"
    }
}

pub fn overflow_history_path() -> &'static str {
    if is_root() {
        "/var/lib/apollo/overflow_history.json"
    } else {
        "/tmp/apollo-overflow_history.json"
    }
}

pub fn rl_threshold_path() -> &'static str {
    if is_root() {
        "/var/lib/apollo/rl_threshold.json"
    } else {
        "/tmp/apollo-rl_threshold.json"
    }
}

pub fn predictive_agent_path() -> &'static str {
    if is_root() {
        "/var/lib/apollo/predictive_agent.json"
    } else {
        "/tmp/apollo-predictive_agent.json"
    }
}

pub fn markov_path() -> &'static str {
    if is_root() {
        "/var/lib/apollo/markov_transitions.json"
    } else {
        "/tmp/apollo-markov_transitions.json"
    }
}

pub fn signal_intelligence_path() -> &'static str {
    if is_root() {
        "/var/lib/apollo/signal_intelligence.json"
    } else {
        "/tmp/apollo-signal_intelligence.json"
    }
}

pub fn holt_winters_path() -> &'static str {
    if is_root() {
        "/var/lib/apollo/holt_winters.json"
    } else {
        "/tmp/apollo-holt_winters.json"
    }
}

pub fn timeline_path() -> &'static str {
    if is_root() {
        "/var/lib/apollo/profile_timeline.jsonl"
    } else {
        "/tmp/apollo-profile_timeline.jsonl"
    }
}

/// Where the operator's micro-canary intent is kept.
///
/// Deliberately its own small file rather than a field in `learned_state.json`:
/// that one is written on a cadence and can lag by minutes, while flipping the
/// canary is an explicit operator act whose record must not be lost to a
/// restart in between.
pub fn canary_intent_path() -> &'static str {
    if is_root() {
        "/var/lib/apollo/canary_intent.json"
    } else {
        "/tmp/apollo-canary_intent.json"
    }
}

pub fn wake_state_path() -> &'static str {
    if is_root() {
        "/var/lib/apollo/wake_state.json"
    } else {
        "/tmp/apollo-wake_state.json"
    }
}

pub fn frozen_state_path() -> &'static str {
    if is_root() {
        "/var/lib/apollo/frozen_state.json"
    } else {
        "/tmp/apollo-frozen_state.json"
    }
}

pub fn hop_groups_path() -> &'static str {
    if is_root() {
        "/var/lib/apollo/hrpo_groups.json"
    } else {
        "/tmp/apollo-hrpo_groups.json"
    }
}

pub fn learned_state_path() -> &'static str {
    if is_root() {
        "/var/lib/apollo/learned_state.json"
    } else {
        "/tmp/apollo-learned_state.json"
    }
}

pub fn installation_id_path() -> &'static str {
    if is_root() {
        "/var/lib/apollo/installation_id"
    } else {
        "/tmp/apollo-installation-id"
    }
}

pub fn skills_path() -> &'static str {
    if is_root() {
        "/var/lib/apollo/optimization_skills.json"
    } else {
        "/tmp/apollo-optimization_skills.json"
    }
}

pub fn temporal_histograms_path() -> &'static str {
    if is_root() {
        "/var/lib/apollo/temporal_histograms.json"
    } else {
        "/tmp/apollo-temporal_histograms.json"
    }
}

pub fn telemetry_output_dir() -> &'static str {
    if is_root() {
        "/var/lib/apollo/telemetry"
    } else {
        "/tmp/apollo-telemetry"
    }
}

pub fn recently_applied_path() -> &'static str {
    if is_root() {
        "/var/lib/apollo/recently_applied.jsonl"
    } else {
        "/tmp/apollo-recently_applied.jsonl"
    }
}

/// Seconds since the macOS kernel booted.
///
/// Reads `kern.boottime` via `sysctlbyname` and subtracts from wall clock.
/// Used by apollo's cold-boot dampener: during the first few minutes after
/// boot, load averages and memory pressure are transiently elevated by
/// Spotlight, cfprefsd, triald, etc., and apollo's stability signals would
/// otherwise compound this noise into false instability penalties.
///
/// Returns `0` if the sysctl fails (conservative — callers then treat the
/// system as "not in cold-boot", i.e. no attenuation).
///
/// References:
/// - [Jain 1991] "The Art of Computer Systems Performance Analysis" §12.2
///   — warm-up period must be excluded from steady-state measurements.
/// - [Denning 1968] "The Working Set Model for Program Behavior" — no
///   stable working set exists during startup; the same applies to system boot.
pub fn system_uptime_secs() -> u64 {
    use std::mem;
    let mut tv: libc::timeval = unsafe { mem::zeroed() };
    let mut size = mem::size_of::<libc::timeval>();
    let name = b"kern.boottime\0";
    // SAFETY: name is NUL-terminated; tv is a valid timeval; size matches.
    let ret = unsafe {
        libc::sysctlbyname(
            name.as_ptr() as *const libc::c_char,
            &mut tv as *mut _ as *mut libc::c_void,
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if ret != 0 || tv.tv_sec == 0 {
        return 0;
    }
    let boot = tv.tv_sec as u64;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    now.saturating_sub(boot)
}

/// Stable boot identity plus monotonic seconds since boot. Unlike daemon-local
/// `Instant`, this survives service restart; unlike wall time, it cannot jump
/// forward when the clock is adjusted.
#[cfg(target_os = "macos")]
pub fn system_boot_session() -> Option<(u64, u64)> {
    extern "C" {
        fn mach_continuous_time() -> u64;
    }

    let mut tv: libc::timeval = unsafe { std::mem::zeroed() };
    let mut size = std::mem::size_of::<libc::timeval>();
    let boot_status = unsafe {
        libc::sysctlbyname(
            c"kern.boottime".as_ptr(),
            &mut tv as *mut _ as *mut libc::c_void,
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if boot_status != 0 || tv.tv_sec <= 0 {
        return None;
    }

    let (numer, denom) = mach_timebase_ratio()?;
    let ticks = unsafe { mach_continuous_time() };
    let monotonic_secs =
        (u128::from(ticks) * u128::from(numer) / u128::from(denom) / 1_000_000_000) as u64;
    let boot_id = (tv.tv_sec as u64).rotate_left(21) ^ tv.tv_usec as u64;
    (boot_id != 0).then_some((boot_id, monotonic_secs))
}

#[cfg(target_os = "macos")]
pub(super) fn mach_timebase_ratio() -> Option<(u32, u32)> {
    #[repr(C)]
    struct MachTimebaseInfo {
        numer: u32,
        denom: u32,
    }

    extern "C" {
        fn mach_timebase_info(info: *mut MachTimebaseInfo) -> i32;
    }

    let mut info = MachTimebaseInfo { numer: 0, denom: 0 };
    (unsafe { mach_timebase_info(&mut info) } == 0 && info.numer != 0 && info.denom != 0)
        .then_some((info.numer, info.denom))
}

/// OS-wide monotonic nanoseconds from POSIX, comparable across processes.
/// Individual event producers may use this clock only when they actually
/// timestamp both boundaries with the same CLOCK_MONOTONIC domain.
pub fn shared_host_monotonic_ns() -> Option<u64> {
    let mut time: libc::timespec = unsafe { std::mem::zeroed() };
    if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut time) } != 0
        || time.tv_sec < 0
        || !(0..1_000_000_000).contains(&time.tv_nsec)
    {
        return None;
    }
    (u64::try_from(time.tv_sec).ok()?)
        .checked_mul(1_000_000_000)?
        .checked_add(u64::try_from(time.tv_nsec).ok()?)
        .filter(|ns| *ns != 0)
}

#[cfg(not(target_os = "macos"))]
pub fn system_boot_session() -> Option<(u64, u64)> {
    use std::sync::OnceLock;
    use std::time::Instant;

    static START: OnceLock<Instant> = OnceLock::new();
    Some((1, START.get_or_init(Instant::now).elapsed().as_secs()))
}

/// Path where novel effective process patterns are logged for scenario generation.
/// Append-only JSONL; read by autoresearch loop to generate targeted tests.
pub fn novel_patterns_path() -> &'static str {
    if is_root() {
        "/var/lib/apollo/novel_patterns.jsonl"
    } else {
        "/tmp/apollo-novel-patterns.jsonl"
    }
}

fn crash_sentinel_path() -> &'static str {
    if is_root() {
        "/var/lib/apollo/session.running"
    } else {
        "/tmp/apollo-session.running"
    }
}

/// Call at daemon startup to detect if the previous session ended abnormally.
///
/// Returns `true` only if the previous session both (a) left a sentinel
/// behind (no clean-shutdown write) AND (b) had been running long enough
/// (≥60 seconds) for the crash to plausibly reflect a real runtime issue
/// rather than a startup-time failure or operator kill.
///
/// Side effect: writes a new sentinel for the current session so the next
/// startup can detect *this* crash too.
///
/// [Gray & Reuter 1992 "Transaction Processing" §3 — crash recovery via
/// write-ahead sentinel; presence = in-progress, absence = clean.]
/// The 60-second minimum-uptime gate avoids treating crash-loops or operator
/// kill cycles as genuine instability — those should be diagnosed, not masked
/// by cautious mode.
pub fn detect_prior_crash() -> bool {
    let path = crash_sentinel_path();
    let crashed = if let Ok(prev) = fs::read_to_string(path) {
        // Parse `started` timestamp from previous sentinel and require ≥60s
        // uptime before treating absence-of-clean-shutdown as a real crash.
        let prev_started = prev
            .split("\"started\":\"")
            .nth(1)
            .and_then(|s| s.split('"').next())
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok());
        match prev_started {
            Some(started) => {
                let lived =
                    chrono::Utc::now().signed_duration_since(started.with_timezone(&chrono::Utc));
                lived.num_seconds() >= 60
            }
            None => true, // unparseable old format → be conservative, treat as crash
        }
    } else {
        false
    };
    // Overwrite (or create) sentinel with current PID + timestamp.
    let _ = fs::write(
        path,
        format!(
            "{{\"pid\":{},\"started\":\"{}\"}}",
            std::process::id(),
            chrono::Utc::now().to_rfc3339()
        ),
    );
    crashed
}

/// Call at the END of a clean shutdown to remove the sentinel.
/// If the daemon is killed (SIGKILL, OOM, kernel panic) this never runs —
/// the sentinel persists, and the next `detect_prior_crash()` returns true.
pub fn remove_crash_sentinel() {
    let _ = fs::remove_file(crash_sentinel_path());
}

// ── Audit Log ───────────────────────────────────────────────────────────────

/// Append a JSON line to the audit log (best-effort, never fails the caller).
pub fn audit_log(entry: &serde_json::Value) {
    audit_log_batch(std::slice::from_ref(entry));
}

/// Append several audit records with one metadata check and one file open.
/// High-cardinality evaluators use this to avoid turning diagnostics into a
/// per-process filesystem hot path.
pub fn audit_log_batch(entries: &[serde_json::Value]) {
    if entries.is_empty() {
        return;
    }

    use std::fs::OpenOptions;
    let path = audit_log_path();
    // Rotate at 2MB (tightened 2026-05-08 from 5MB after macOS flagged the
    // daemon for excessive sustained-write rate). Caps disk usage at ~4MB
    // (live + .1) and shortens rotation cadence so old policy decisions
    // roll off SSD pages sooner.
    if let Ok(meta) = fs::metadata(path) {
        if meta.len() > 2 * 1024 * 1024 {
            let rotated = format!("{path}.1");
            let _ = fs::remove_file(&rotated);
            let _ = fs::rename(path, &rotated);
        }
    }
    if let Ok(f) = OpenOptions::new().create(true).append(true).open(path) {
        let mut writer = std::io::BufWriter::new(f);
        for entry in entries {
            let _ = writeln!(writer, "{entry}");
        }
    }
}

// ── Persistence Helpers ─────────────────────────────────────────────────────

pub fn write_metrics(path: &Path, metrics: &RuntimeMetrics) {
    write_json(path, metrics, Some(0o600));
}

pub fn write_governor_state(path: &Path, governor: &ProfileGovernor) {
    write_json(path, &governor.to_persisted(), Some(0o600));
}

pub fn load_governor_state(path: &Path, fallback_profile: OptimizationProfile) -> ProfileGovernor {
    if let Ok(data) = HardPath::read_to_string_limited(path, 1024 * 1024) {
        if let Ok(state) = serde_json::from_str::<GovernorPersisted>(&data) {
            return ProfileGovernor::from_persisted(state);
        }
    }
    ProfileGovernor::new(fallback_profile)
}

pub fn append_timeline(path: &Path, transition: &ProfileTransition) {
    append_jsonl(path, transition);
    rotate_timeline(path);
}

pub fn rotate_timeline(path: &Path) {
    // Keep cap small (2MB) and only 1 rotation — was 10MB × 3 = 30MB per log.
    // discrepancy.jsonl alone had 3 × 10MB = 30MB of stale ML override logs.
    const MAX_BYTES: u64 = 2 * 1024 * 1024;
    if fs::symlink_metadata(path)
        .map(|m| !m.file_type().is_symlink() && m.len() > MAX_BYTES)
        .unwrap_or(false)
    {
        let p1 = format!("{}.1", path.display());
        // Remove old rotation and replace with current file.
        let _ = fs::remove_file(&p1);
        let _ = fs::rename(path, &p1);
    }
}

// ── Wake State ──────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WakeStatePersisted {
    pub last_wake_at: Option<DateTime<Utc>>,
    pub post_wake_grace_until: Option<DateTime<Utc>>,
    /// 2026-05-12: opposite-of-grace window. After sleep, file-backed page
    /// cache plus background daemons hold ~1-2 GB on M1 8GB that the user
    /// already paid for hours ago. This timestamp marks the deadline after
    /// which the post-wake aggressive purge mode stops bypassing the page
    /// reclaim pressure gate. Set 30s ahead at wake-detect time; expired
    /// timestamps are cleared per cycle just like grace.
    #[serde(default)]
    pub post_wake_reclaim_until: Option<DateTime<Utc>>,
    pub post_wake_policy: String,
}

#[derive(Debug, Clone)]
pub struct WakeRuntimeState {
    pub last_cycle_wallclock: DateTime<Utc>,
    pub last_wake_at: Option<DateTime<Utc>>,
    pub post_wake_grace_until: Option<DateTime<Utc>>,
    pub post_wake_reclaim_until: Option<DateTime<Utc>>,
    pub post_wake_policy: String,
}

pub fn write_wake_state(path: &Path, state: &WakeRuntimeState) {
    let persisted = WakeStatePersisted {
        last_wake_at: state.last_wake_at,
        post_wake_grace_until: state.post_wake_grace_until,
        post_wake_reclaim_until: state.post_wake_reclaim_until,
        post_wake_policy: state.post_wake_policy.clone(),
    };
    write_json(path, &persisted, Some(0o600));
}

pub fn load_wake_state(path: &Path) -> WakeRuntimeState {
    let now = Utc::now();
    if let Ok(data) = HardPath::read_to_string_limited(path, 1024 * 1024) {
        if let Ok(state) = serde_json::from_str::<WakeStatePersisted>(&data) {
            return WakeRuntimeState {
                last_cycle_wallclock: now,
                last_wake_at: state.last_wake_at,
                post_wake_grace_until: state.post_wake_grace_until,
                post_wake_reclaim_until: state.post_wake_reclaim_until,
                post_wake_policy: state.post_wake_policy,
            };
        }
    }
    WakeRuntimeState {
        last_cycle_wallclock: now,
        last_wake_at: None,
        post_wake_grace_until: None,
        post_wake_reclaim_until: None,
        post_wake_policy: "grace-60s".to_string(),
    }
}

// ── Frozen State ────────────────────────────────────────────────────────────

/// Single background writer thread for frozen_state.json.
///
/// C3 fix (round-3): callers always invoke `write_frozen_state` while holding
/// `state.frozen_state` — the previous implementation did the disk write
/// synchronously, blocking the entire main loop on a slow disk (observed
/// 200ms+ on a loaded SSD).  The snapshot (`FrozenStatePersisted`) is built
/// cheaply under the caller's lock, then handed to a dedicated writer thread
/// via mpsc.  Lock is released immediately after `send`.
fn frozen_state_writer(
) -> &'static std::sync::mpsc::Sender<(std::path::PathBuf, FrozenStatePersisted)> {
    use std::sync::OnceLock;
    static TX: OnceLock<std::sync::mpsc::Sender<(std::path::PathBuf, FrozenStatePersisted)>> =
        OnceLock::new();
    TX.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel::<(std::path::PathBuf, FrozenStatePersisted)>();
        std::thread::Builder::new()
            .name("apollo-frozen-writer".to_string())
            .spawn(move || {
                while let Ok((path, state)) = rx.recv() {
                    // Coalesce: if the queue already has newer entries for the
                    // same path, drop intermediate ones to avoid amplifying disk
                    // writes during rapid bursts.
                    let mut latest = state;
                    let mut target = path;
                    while let Ok((p, s)) = rx.try_recv() {
                        if p == target {
                            latest = s;
                        } else {
                            // Different path — flush current then switch.
                            write_json(&target, &latest, Some(0o600));
                            target = p;
                            latest = s;
                        }
                    }
                    write_json(&target, &latest, Some(0o600));
                }
            })
            .expect("failed to spawn apollo-frozen-writer");
        tx
    })
}

fn frozen_snapshot(
    frozen_state: &HashMap<u32, FrozenEntry>,
    boot_id: Option<u64>,
) -> FrozenStatePersisted {
    FrozenStatePersisted {
        boot_id,
        frozen: frozen_state
            .iter()
            .filter(|(pid, entry)| valid_frozen_birth(**pid, entry.start_sec, entry.start_usec))
            .map(|(pid, entry)| FrozenPidEntry {
                pid: *pid,
                since: entry.frozen_at,
                name: entry.process_name.clone(),
                start_sec: entry.start_sec,
                start_usec: entry.start_usec,
                original_jetsam_priority: entry.original_jetsam_priority,
            })
            .collect(),
    }
}

pub fn write_frozen_state(path: &Path, frozen_state: &HashMap<u32, FrozenEntry>) {
    let persisted = frozen_snapshot(frozen_state, system_boot_session().map(|(id, _)| id));
    // Hand off to writer thread; caller may still hold the frozen_state lock
    // but that's fine because we don't need it after the snapshot is built.
    let _ = frozen_state_writer().send((path.to_path_buf(), persisted));
}

pub fn load_frozen_state(path: &Path) -> HashMap<u32, FrozenEntry> {
    if let Ok(data) = HardPath::read_to_string_limited(path, 10 * 1024 * 1024) {
        if let Ok(state) = serde_json::from_str::<FrozenStatePersisted>(&data) {
            return recover_frozen_snapshot(state, system_boot_session().map(|(id, _)| id));
        }
    }
    HashMap::new()
}

fn valid_frozen_birth(pid: u32, start_sec: u64, start_usec: Option<u64>) -> bool {
    pid > 0
        && pid <= i32::MAX as u32
        && start_sec > 0
        && start_usec.is_some_and(|us| us < 1_000_000)
}

fn recover_frozen_snapshot(
    state: FrozenStatePersisted,
    boot_id: Option<u64>,
) -> HashMap<u32, FrozenEntry> {
    if boot_id.is_none_or(|id| id == 0) || state.boot_id != boot_id {
        if !state.frozen.is_empty() {
            tracing::warn!("frozen-state recovery skipped: missing or foreign boot identity");
        }
        return HashMap::new();
    }
    let mut entries = HashMap::new();
    let mut seen = std::collections::HashSet::new();
    for e in state.frozen {
        if !seen.insert(e.pid) {
            entries.remove(&e.pid);
            continue;
        }
        if valid_frozen_birth(e.pid, e.start_sec, e.start_usec) {
            entries.insert(
                e.pid,
                FrozenEntry {
                    frozen_at: e.since,
                    source: FreezeSource::MainLoop,
                    pressure_at_freeze: 1.0,
                    process_name: e.name,
                    start_sec: e.start_sec,
                    start_usec: e.start_usec,
                    original_jetsam_priority: e
                        .original_jetsam_priority
                        .filter(|prior| *prior >= 0),
                },
            );
        }
    }
    entries
}

/// A fresh kernel lookup must match the birth that Apollo actually stopped.
pub fn frozen_process_identity(pid: u32, entry: &FrozenEntry) -> Option<ProcessIdentity> {
    if !valid_frozen_birth(pid, entry.start_sec, entry.start_usec) {
        return None;
    }
    ProcessIdentity::from_pid(pid).filter(|current| {
        current.start_sec == entry.start_sec && Some(current.start_usec) == entry.start_usec
    })
}

/// Loss of visibility is not proof that an owned stop can be forgotten.
pub fn frozen_birth_definitively_stale(pid: u32, sec: u64, usec: Option<u64>) -> bool {
    if !valid_frozen_birth(pid, sec, usec) {
        return true;
    }
    birth_proven_stale(sec, usec, ProcessIdentity::birth_for_pid(pid), || {
        let rc = unsafe { libc::kill(pid as i32, 0) };
        rc != 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
    })
}

fn birth_proven_stale(
    sec: u64,
    usec: Option<u64>,
    observed: Option<(u64, u64)>,
    confirmed_absent: impl FnOnce() -> bool,
) -> bool {
    match observed {
        Some((s, u)) => s != sec || Some(u) != usec,
        None => confirmed_absent(),
    }
}

// ── Freeze Logic ────────────────────────────────────────────────────────────

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct UnfreezeOutcome {
    pub applied_pids: Vec<u32>,
    pub stale_pids: Vec<u32>,
    pub failed_pids: Vec<u32>,
    /// SIGCONT succeeded, but restoring the captured jetsam band was refused.
    pub jetsam_blocked: Vec<(u32, String)>,
    /// SIGCONT succeeded, but restoring the captured jetsam band failed.
    pub jetsam_failed: Vec<(u32, String)>,
}

impl UnfreezeOutcome {
    pub fn applied_count(&self) -> u64 {
        self.applied_pids.len() as u64
    }

    pub fn forgettable_pids(&self) -> impl Iterator<Item = u32> + '_ {
        self.applied_pids
            .iter()
            .chain(self.stale_pids.iter())
            .copied()
    }
}

pub fn unfreeze_outcome_events(
    action_key: &str,
    source: &str,
    cycle: u64,
    outcome: &UnfreezeOutcome,
) -> CycleDecisionEvents {
    let mut events = CycleDecisionEvents::default();
    for pid in &outcome.applied_pids {
        events.push(ActuatorDecisionEvent::local(
            action_key,
            format!("pid:{pid}"),
            cycle,
            ActuatorDecisionOutcome::Reverted,
            source,
            "verified SIGCONT applied",
        ));
    }
    for pid in &outcome.stale_pids {
        events.push(ActuatorDecisionEvent::local(
            action_key,
            format!("pid:{pid}"),
            cycle,
            ActuatorDecisionOutcome::Blocked,
            source,
            "stale process identity",
        ));
    }
    for pid in &outcome.failed_pids {
        events.push(ActuatorDecisionEvent::local(
            action_key,
            format!("pid:{pid}"),
            cycle,
            ActuatorDecisionOutcome::Failed,
            source,
            "SIGCONT failed",
        ));
    }
    for (pid, error) in &outcome.jetsam_blocked {
        events.push(ActuatorDecisionEvent::local(
            action_key,
            format!("pid:{pid}"),
            cycle,
            ActuatorDecisionOutcome::Blocked,
            source,
            format!("protected process: jetsam restore refused: {error}"),
        ));
    }
    for (pid, error) in &outcome.jetsam_failed {
        events.push(ActuatorDecisionEvent::local(
            action_key,
            format!("pid:{pid}"),
            cycle,
            ActuatorDecisionOutcome::Failed,
            source,
            format!("jetsam restore failed: {error}"),
        ));
    }
    events
}

fn jetsam_restore_can_be_retried(start_sec: u64, prior: i32) -> bool {
    start_sec > 0 && prior >= 0
}

fn retain_failed_jetsam_restore(pid: u32, entry: &FrozenEntry, prior: i32) {
    let Some(start_usec) = entry.start_usec else {
        return;
    };
    if !jetsam_restore_can_be_retried(entry.start_sec, prior) {
        return;
    }
    crate::engine::effect_ledger::record_global(
        crate::engine::effect_ledger::AppliedEffect::JetsamPriority { pid, prior },
        std::time::Duration::ZERO,
        (entry.start_sec, start_usec),
        "unfreeze: retry jetsam restore",
    );
}

pub fn record_jetsam_restore(outcome: &mut UnfreezeOutcome, pid: u32, result: Result<(), String>) {
    if let Err(error) = result {
        if crate::engine::effect_ledger::memorystatus_permission_refusal(&error) {
            outcome.jetsam_blocked.push((pid, error));
        } else {
            outcome.jetsam_failed.push((pid, error));
        }
    }
}

fn send_sigcont_if(pid: u32, outcome: &mut UnfreezeOutcome, authorized: &mut impl FnMut() -> bool) {
    if !authorized() {
        return;
    }
    let rc = unsafe { libc::kill(pid as i32, libc::SIGCONT) };
    if rc == 0 {
        outcome.applied_pids.push(pid);
        return;
    }

    let errno = std::io::Error::last_os_error().raw_os_error();
    if errno == Some(libc::ESRCH) {
        outcome.stale_pids.push(pid);
    } else {
        tracing::warn!(pid, ?errno, "SIGCONT failed; retaining frozen-state entry");
        outcome.failed_pids.push(pid);
    }
}

/// Classify frozen identities without issuing SIGCONT.
/// Live restoration requires the durable saga broker; this helper never
/// mutates a process.
pub fn unfreeze_pids_verified_outcome(entries: &HashMap<u32, FrozenEntry>) -> UnfreezeOutcome {
    let mut outcome = UnfreezeOutcome::default();
    for (&pid, entry) in entries.iter() {
        if crate::engine::proc_taskinfo::is_zombie_pid(pid) {
            outcome.stale_pids.push(pid);
            continue;
        }
        if frozen_process_identity(pid, entry).is_none() {
            if frozen_birth_definitively_stale(pid, entry.start_sec, entry.start_usec) {
                outcome.stale_pids.push(pid);
            } else {
                outcome.failed_pids.push(pid);
            }
            continue;
        }
        outcome.failed_pids.push(pid);
    }
    outcome
}

/// Identity-verified unfreeze with a revocable callback checked at each kernel
/// mutation boundary. This retains the legacy helper's result contract.
pub fn unfreeze_pids_verified_outcome_if(
    entries: &HashMap<u32, FrozenEntry>,
    mut authorized: impl FnMut() -> bool,
) -> UnfreezeOutcome {
    let mut outcome = UnfreezeOutcome::default();
    for (&pid, entry) in entries.iter() {
        if crate::engine::proc_taskinfo::is_zombie_pid(pid) {
            outcome.stale_pids.push(pid);
            continue;
        }

        if !authorized() {
            continue;
        }
        if frozen_process_identity(pid, entry).is_none() {
            if frozen_birth_definitively_stale(pid, entry.start_sec, entry.start_usec) {
                outcome.stale_pids.push(pid);
            } else {
                outcome.failed_pids.push(pid);
            }
            continue;
        }

        let applied_before = outcome.applied_pids.len();
        send_sigcont_if(pid, &mut outcome, &mut authorized);
        // A5/D1 restoration: if we captured a jetsam priority at freeze
        // time, restore it verbatim instead of letting the caller clobber
        // it with a blanket FOREGROUND.
        if outcome.applied_pids.len() > applied_before {
            if let Some(prio) = entry.original_jetsam_priority {
                let failed = if authorized() && frozen_process_identity(pid, entry).is_some() {
                    let result = crate::engine::jetsam_control::set_priority(pid, prio);
                    let failed = result.is_err();
                    record_jetsam_restore(&mut outcome, pid, result);
                    failed
                } else {
                    outcome
                        .jetsam_blocked
                        .push((pid, "jetsam restore authority denied".to_string()));
                    true
                };
                if failed && frozen_process_identity(pid, entry).is_some() {
                    retain_failed_jetsam_restore(pid, entry, prio);
                }
            }
        }
    }
    outcome
}

pub fn unfreeze_pids_verified(entries: &HashMap<u32, FrozenEntry>) -> u64 {
    unfreeze_pids_verified_outcome(entries).applied_count()
}

/// Returns true when a frozen process should be thawed.
pub fn should_unfreeze(elapsed_secs: i64, pressure_at_freeze: f64, current_pressure: f64) -> bool {
    let ttl_expired = elapsed_secs > FREEZE_TTL_SECS;
    let pressure_recovered = elapsed_secs >= 30
        && pressure_at_freeze > 0.0
        && (current_pressure <= pressure_at_freeze * 0.6
            || (pressure_at_freeze - current_pressure) >= 0.05);
    let stale_with_improvement = elapsed_secs >= 120 && current_pressure < pressure_at_freeze;
    ttl_expired || pressure_recovered || stale_with_improvement
}

/// Rotate frozen processes when >=2 frozen and oldest >=60s.
pub fn should_rotate_oldest(elapsed_secs: i64, total_frozen: usize) -> bool {
    total_frozen >= 2 && elapsed_secs >= 60
}

// ── Misc Helpers ────────────────────────────────────────────────────────────

pub fn battery_pressure_boost(power_mgr: &PowerManager) -> f64 {
    use crate::engine::power_management::BatteryMode;
    if !power_mgr.is_on_battery() {
        return 0.0;
    }
    // 2026-05-11: halved from 0.04/0.10/0.18 → 0.02/0.05/0.10 after NotebookLM
    // peer review flagged the Critical (+0.18) boost as too volatile on M1 8GB
    // — it pushed effective_pressure ≥ 0.75 (Step 2 SIGSTOP gate) at raw
    // memory_pressure as low as 0.57, increasing the risk of Brave IPC
    // timeouts (the regression that motivated commit 712b927).
    // The reduced curve keeps Step 1 (E-core demote + PurgePurgeable) as the
    // primary mobility actuator and reserves Step 2 SIGSTOP for genuine
    // physical-memory crises rather than software-induced ones.
    // [Hellerstein 2004] control targets reflect operating regime
    // [Camacho 2007] predictive control grounded in platform physical limits.
    match power_mgr.battery_mode_current() {
        BatteryMode::Normal => 0.02,
        BatteryMode::LowPower => 0.05,
        BatteryMode::Critical => 0.10,
    }
}

/// Merge seed policy patterns into `policy` as a floor.
pub fn merge_seed_into(policy: &mut LearnedPolicy) {
    let seed: LearnedPolicy =
        serde_json::from_str(SEED_POLICY).expect("BUG: embedded policy_clean.json is invalid");
    use std::sync::Arc;
    for pat in seed.protected_patterns.iter() {
        if !policy.protected_patterns.contains(pat) {
            Arc::make_mut(&mut policy.protected_patterns).push(pat.clone());
        }
    }
    for pat in seed.interactive_patterns.iter() {
        if !policy.interactive_patterns.contains(pat) && !policy.protected_patterns.contains(pat) {
            Arc::make_mut(&mut policy.interactive_patterns).push(pat.clone());
        }
    }
    for pat in seed.noise_patterns.iter() {
        if !policy.noise_patterns.contains(pat)
            && !policy.protected_patterns.contains(pat)
            && !policy.interactive_patterns.contains(pat)
        {
            Arc::make_mut(&mut policy.noise_patterns).push(pat.clone());
        }
    }
    // Snapshot Arcs (refcount bump) so retain closures can read while make_mut
    // borrows the target Arc mutably. Arc::make_mut clones the inner Vec only
    // if shared (refcount > 1), so these snapshot Arcs trigger clone-on-write.
    let protected_snap = policy.protected_patterns.clone();
    Arc::make_mut(&mut policy.interactive_patterns).retain(|p| !protected_snap.contains(p));
    let interactive_snap = policy.interactive_patterns.clone();
    Arc::make_mut(&mut policy.noise_patterns)
        .retain(|p| !protected_snap.contains(p) && !interactive_snap.contains(p));
}

pub fn pid_start_time(pid: u32) -> (u64, u64) {
    ProcessIdentity::birth_for_pid(pid).unwrap_or((0, 0))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReversibleJetsamOutcome {
    Applied,
    Refreshed,
    Unchanged,
    Stale,
    Blocked,
}

/// Withhold a new background Jetsam write unless a durable saga permit exists.
/// This helper has no such permit, so a process that is not already in the
/// background band is left unchanged and reported as Blocked. An existing
/// background lease may still be refreshed. Identity is checked before the
/// priority read so a recycled PID cannot inherit a retained lease.
pub fn apply_reversible_background_jetsam(
    pid: u32,
    expected_name: Option<&str>,
    ttl: Duration,
    owner: &'static str,
    continuity_guardian: &mut ContinuityGuardian,
) -> Result<ReversibleJetsamOutcome, String> {
    use crate::engine::effect_ledger::{refresh_global_if_justification, AppliedEffect};
    use crate::engine::jetsam_control::{self, priority};

    let Some(identity) = ProcessIdentity::from_pid(pid) else {
        return Ok(ReversibleJetsamOutcome::Stale);
    };
    if !identity.matches_exact(expected_name, identity.start_sec, identity.start_usec) {
        return Ok(ReversibleJetsamOutcome::Stale);
    }

    let prior = jetsam_control::get_priority(pid)
        .ok_or_else(|| format!("jetsam priority unreadable for pid {pid}"))?;
    if !identity.is_still_valid() {
        return Ok(ReversibleJetsamOutcome::Stale);
    }

    if prior != priority::BACKGROUND {
        // A new background Jetsam band is a kernel write. This helper has no
        // consumed durable saga permit, so the write fails closed before any
        // continuity decision can be mistaken for authorization.
        return Ok(ReversibleJetsamOutcome::Blocked);
    }

    continuity_guardian
        .authorize_direct_effect(
            ActionRisk::Disruptive,
            DirectActionTarget {
                pid,
                start_sec: identity.start_sec,
                start_usec: identity.start_usec,
            },
            AuthorityPurpose::Normal,
        )
        .map_err(|blocker| format!("continuity-guardian:{}", blocker.as_str()))?;

    let effect_key = AppliedEffect::JetsamPriority { pid, prior: 0 };
    Ok(
        if refresh_global_if_justification(
            &effect_key,
            ttl,
            (identity.start_sec, identity.start_usec),
            owner,
        ) {
            ReversibleJetsamOutcome::Refreshed
        } else {
            ReversibleJetsamOutcome::Unchanged
        },
    )
}

pub fn parse_profile(input: &str) -> OptimizationProfile {
    match input {
        "aggressive-root" => OptimizationProfile::AggressiveRoot,
        "safe-root" => OptimizationProfile::SafeRoot,
        _ => OptimizationProfile::BalancedRoot,
    }
}

pub fn compute_p95(samples: &[u64]) -> f64 {
    if samples.is_empty() {
        return 0.0;
    }
    let mut sorted = samples.to_vec();
    let idx = (((sorted.len() - 1) as f64) * 0.95).round() as usize;
    *sorted.select_nth_unstable(idx).1 as f64
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AsyncCommandMetric {
    MaintenancePurge,
    SurvivalPurge,
    CliPurge,
    ContinuityPurge,
    Spotlight,
    Test,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AsyncCommandSubmission {
    pub correlation_id: u64,
    pub action_key: String,
    pub target: String,
    pub source: String,
    pub metric: AsyncCommandMetric,
}

impl AsyncCommandSubmission {
    pub fn pending_event(&self, cycle: u64) -> ActuatorDecisionEvent {
        ActuatorDecisionEvent::local(
            &self.action_key,
            &self.target,
            cycle,
            ActuatorDecisionOutcome::Pending,
            &self.source,
            "command queued; completion pending",
        )
        .with_correlation(self.correlation_id)
        .with_async_command()
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AsyncCommandCompletionStats {
    pub completed: u64,
    pub failed: u64,
    pub expired: u64,
    pub maintenance_purges_applied: u64,
    pub survival_purges_applied: u64,
    pub cli_purges_applied: u64,
    pub continuity_purges_applied: u64,
    pub continuity_purges_failed: u64,
    pub spotlight_applied: u64,
}

impl AsyncCommandCompletionStats {
    fn merge(&mut self, other: Self) {
        self.completed = self.completed.saturating_add(other.completed);
        self.failed = self.failed.saturating_add(other.failed);
        self.expired = self.expired.saturating_add(other.expired);
        self.maintenance_purges_applied = self
            .maintenance_purges_applied
            .saturating_add(other.maintenance_purges_applied);
        self.survival_purges_applied = self
            .survival_purges_applied
            .saturating_add(other.survival_purges_applied);
        self.cli_purges_applied = self
            .cli_purges_applied
            .saturating_add(other.cli_purges_applied);
        self.continuity_purges_applied = self
            .continuity_purges_applied
            .saturating_add(other.continuity_purges_applied);
        self.continuity_purges_failed = self
            .continuity_purges_failed
            .saturating_add(other.continuity_purges_failed);
        self.spotlight_applied = self
            .spotlight_applied
            .saturating_add(other.spotlight_applied);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AsyncCommandSubmitError {
    Full,
    WorkerUnavailable,
    InvalidAuthority,
}

impl std::fmt::Display for AsyncCommandSubmitError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Full => "asynchronous command queue full",
            Self::WorkerUnavailable => "asynchronous command worker unavailable",
            Self::InvalidAuthority => "purge authority invalid or already consumed",
        })
    }
}

enum AsyncCommandKind {
    Purge,
    Spotlight {
        action: super::action_types::RootAction,
        permit: super::causal_saga_consumption::EffectPermit,
        directory: std::path::PathBuf,
        key: super::causal_saga::Digest,
    },
    #[cfg(test)]
    TestProgram(String),
    #[cfg(test)]
    TestDelay(Duration, bool),
}

struct AsyncCommandJob {
    kind: AsyncCommandKind,
    submission: AsyncCommandSubmission,
}

struct AsyncCommandCompletion {
    submission: AsyncCommandSubmission,
    success: bool,
    detail: String,
}

/// Loop-owned, fixed-capacity command handoff. Submitting and draining use
/// non-blocking channel operations; only the dedicated worker waits for child
/// completion. The completion channel is also bounded, so memory cannot grow
/// with slow or failed external commands.
pub struct AsyncCommandQueue {
    jobs: SyncSender<AsyncCommandJob>,
    completions: Receiver<AsyncCommandCompletion>,
    next_correlation_id: AtomicU64,
    last_purge_authority_nonce: AtomicU64,
    pending: RefCell<Vec<AsyncCommandSubmission>>,
    shutdown_finalized: Cell<bool>,
}

impl Default for AsyncCommandQueue {
    fn default() -> Self {
        Self::new()
    }
}

impl AsyncCommandQueue {
    pub fn new() -> Self {
        let (job_tx, job_rx) = mpsc::sync_channel::<AsyncCommandJob>(ASYNC_COMMAND_QUEUE_CAPACITY);
        let (completion_tx, completion_rx) =
            mpsc::sync_channel::<AsyncCommandCompletion>(ASYNC_COMMAND_QUEUE_CAPACITY);
        let _ = std::thread::Builder::new()
            .name("apollo-command-completion".to_string())
            .spawn(move || async_command_worker(job_rx, completion_tx));
        Self {
            jobs: job_tx,
            completions: completion_rx,
            next_correlation_id: AtomicU64::new(1),
            last_purge_authority_nonce: AtomicU64::new(0),
            pending: RefCell::new(Vec::with_capacity(ASYNC_COMMAND_PENDING_CAPACITY)),
            shutdown_finalized: Cell::new(false),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn submit_purge(
        &self,
        authority: PurgeAuthority,
        identity: ContinuityIdentity,
        now_ms: u64,
        action_key: &str,
        target: &str,
        source: &str,
        metric: AsyncCommandMetric,
    ) -> Result<AsyncCommandSubmission, AsyncCommandSubmitError> {
        if !authority.validates(identity, now_ms) {
            return Err(AsyncCommandSubmitError::InvalidAuthority);
        }
        let nonce = authority.nonce();
        if nonce == 0
            || self
                .last_purge_authority_nonce
                .fetch_update(Ordering::AcqRel, Ordering::Acquire, |previous| {
                    (nonce > previous).then_some(nonce)
                })
                .is_err()
        {
            return Err(AsyncCommandSubmitError::InvalidAuthority);
        }
        self.submit(AsyncCommandKind::Purge, action_key, target, source, metric)
    }

    pub(crate) fn submit_spotlight(
        &self,
        action: super::action_types::RootAction,
        permit: super::causal_saga_consumption::EffectPermit,
        directory: std::path::PathBuf,
        key: super::causal_saga::Digest,
    ) -> Result<AsyncCommandSubmission, AsyncCommandSubmitError> {
        let super::action_types::RootAction::ToggleSpotlight { enabled, .. } = &action else {
            return Err(AsyncCommandSubmitError::InvalidAuthority);
        };
        let target = if *enabled { "enabled" } else { "disabled" };
        self.submit(
            AsyncCommandKind::Spotlight {
                action,
                permit,
                directory,
                key,
            },
            "spotlight:indexing",
            target,
            "actuation-broker",
            AsyncCommandMetric::Spotlight,
        )
    }

    #[cfg(test)]
    fn submit_test_program(
        &self,
        program: &str,
        action_key: &str,
        target: &str,
        source: &str,
    ) -> Result<AsyncCommandSubmission, AsyncCommandSubmitError> {
        self.submit(
            AsyncCommandKind::TestProgram(program.to_string()),
            action_key,
            target,
            source,
            AsyncCommandMetric::Test,
        )
    }

    #[cfg(test)]
    fn submit_test_delay(
        &self,
        delay: Duration,
        success: bool,
        action_key: &str,
        target: &str,
        source: &str,
    ) -> Result<AsyncCommandSubmission, AsyncCommandSubmitError> {
        self.submit(
            AsyncCommandKind::TestDelay(delay, success),
            action_key,
            target,
            source,
            AsyncCommandMetric::Test,
        )
    }

    fn submit(
        &self,
        kind: AsyncCommandKind,
        action_key: &str,
        target: &str,
        source: &str,
        metric: AsyncCommandMetric,
    ) -> Result<AsyncCommandSubmission, AsyncCommandSubmitError> {
        if self.shutdown_finalized.get() {
            return Err(AsyncCommandSubmitError::WorkerUnavailable);
        }
        if self.pending.borrow().len() >= ASYNC_COMMAND_PENDING_CAPACITY {
            return Err(AsyncCommandSubmitError::Full);
        }
        let correlation_id = self.next_correlation_id.fetch_add(1, Ordering::Relaxed);
        let submission = AsyncCommandSubmission {
            correlation_id: correlation_id.max(1),
            action_key: bound_async_text(action_key, 320),
            target: bound_async_text(target, 256),
            source: bound_async_text(source, 48),
            metric,
        };
        match self.jobs.try_send(AsyncCommandJob {
            kind,
            submission: submission.clone(),
        }) {
            Ok(()) => {
                self.pending.borrow_mut().push(submission.clone());
                Ok(submission)
            }
            Err(TrySendError::Full(_)) => Err(AsyncCommandSubmitError::Full),
            Err(TrySendError::Disconnected(_)) => Err(AsyncCommandSubmitError::WorkerUnavailable),
        }
    }

    pub fn drain_decision_events(
        &self,
        cycle: u64,
        events: &mut CycleDecisionEvents,
    ) -> AsyncCommandCompletionStats {
        let mut stats = AsyncCommandCompletionStats::default();
        for _ in 0..ASYNC_COMMAND_QUEUE_CAPACITY {
            let completion = match self.completions.try_recv() {
                Ok(completion) => completion,
                Err(TryRecvError::Empty | TryRecvError::Disconnected) => break,
            };
            let Some(pending_index) =
                self.pending.borrow().iter().position(|pending| {
                    pending.correlation_id == completion.submission.correlation_id
                })
            else {
                // Shutdown already terminally expired this identity.
                continue;
            };
            self.pending.borrow_mut().swap_remove(pending_index);
            stats.completed = stats.completed.saturating_add(1);
            stats.failed = stats.failed.saturating_add(u64::from(!completion.success));
            if !completion.success
                && completion.submission.metric == AsyncCommandMetric::ContinuityPurge
            {
                stats.continuity_purges_failed = stats.continuity_purges_failed.saturating_add(1);
            }
            if completion.success {
                match completion.submission.metric {
                    AsyncCommandMetric::MaintenancePurge => {
                        stats.maintenance_purges_applied =
                            stats.maintenance_purges_applied.saturating_add(1);
                    }
                    AsyncCommandMetric::SurvivalPurge => {
                        stats.survival_purges_applied =
                            stats.survival_purges_applied.saturating_add(1);
                    }
                    AsyncCommandMetric::CliPurge => {
                        stats.cli_purges_applied = stats.cli_purges_applied.saturating_add(1);
                    }
                    AsyncCommandMetric::ContinuityPurge => {
                        stats.continuity_purges_applied =
                            stats.continuity_purges_applied.saturating_add(1);
                    }
                    AsyncCommandMetric::Spotlight => {
                        stats.spotlight_applied = stats.spotlight_applied.saturating_add(1);
                    }
                    AsyncCommandMetric::Test => {}
                }
            }
            events.push(
                ActuatorDecisionEvent::local(
                    completion.submission.action_key,
                    completion.submission.target,
                    cycle,
                    if completion.success {
                        ActuatorDecisionOutcome::Applied
                    } else {
                        ActuatorDecisionOutcome::Failed
                    },
                    completion.submission.source,
                    completion.detail,
                )
                .with_correlation(completion.submission.correlation_id)
                .with_async_command(),
            );
        }
        stats
    }

    /// Terminally account for every admitted command without waiting for an
    /// external process. Ready completions retain their exact exit status;
    /// every other correlation expires once and any later worker result is
    /// ignored because it no longer exists in the loop-owned pending set.
    pub fn finalize_shutdown(
        &self,
        cycle: u64,
        events: &mut CycleDecisionEvents,
    ) -> AsyncCommandCompletionStats {
        self.shutdown_finalized.set(true);
        let mut stats = AsyncCommandCompletionStats::default();
        // Three non-blocking drains cover the fixed 65-command admission
        // envelope even when the worker refills the 32-slot completion queue
        // while shutdown is consuming it.
        for _ in 0..3 {
            stats.merge(self.drain_decision_events(cycle, events));
        }
        let pending = self.pending.take();
        for submission in pending {
            stats.expired = stats.expired.saturating_add(1);
            events.push(
                ActuatorDecisionEvent::local(
                    submission.action_key,
                    submission.target,
                    cycle,
                    ActuatorDecisionOutcome::Expired,
                    submission.source,
                    "command unresolved at graceful shutdown; authority cancelled",
                )
                .with_correlation(submission.correlation_id)
                .with_async_command(),
            );
        }
        stats
    }
}

fn async_command_worker(
    jobs: Receiver<AsyncCommandJob>,
    completions: SyncSender<AsyncCommandCompletion>,
) {
    while let Ok(job) = jobs.recv() {
        let (success, detail) = match job.kind {
            AsyncCommandKind::Purge => async_command_result(
                std::process::Command::new("purge")
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status(),
            ),
            AsyncCommandKind::Spotlight {
                action,
                permit,
                directory,
                key,
            } => {
                let anchor = *permit.anchor();
                if !anchor.verifies(&key) || permit.authorize_action(&action).is_err() {
                    (false, "invalid owned Spotlight permit".into())
                } else if let super::action_types::RootAction::ToggleSpotlight { enabled, .. } =
                    action
                {
                    // mdutil's mutation exit status is only command evidence. Query
                    // the host independently and grant Applied only when every
                    // reported volume agrees with the requested state.
                    let mutation =
                        run_mdutil_bounded(&["-a", "-i", if enabled { "on" } else { "off" }]);
                    let (command_exit_code, mutation_ok, mutation_detail) = match mutation {
                        Ok(output) => (
                            output.status.code(),
                            output.status.success(),
                            format!(
                                "mutation_stderr={}",
                                String::from_utf8_lossy(&output.stderr)
                                    .chars()
                                    .take(512)
                                    .collect::<String>()
                            ),
                        ),
                        Err(error) => (None, false, format!("mutation_spawn_error={error}")),
                    };
                    let observation = run_mdutil_bounded(&["-a", "-s"]);
                    let (observation_exit_code, volumes, observation_complete, observation_detail) =
                        match observation {
                            Ok(output) if output.status.success() => {
                                let stdout = String::from_utf8_lossy(&output.stdout);
                                let (volumes, complete, detail) =
                                    parse_spotlight_indexing_status(&stdout);
                                (output.status.code(), volumes, complete, detail)
                            }
                            Ok(output) => (
                                output.status.code(),
                                Vec::new(),
                                false,
                                format!(
                                    "observation_stderr={}",
                                    String::from_utf8_lossy(&output.stderr)
                                        .chars()
                                        .take(512)
                                        .collect::<String>()
                                ),
                            ),
                            Err(error) => (
                                None,
                                Vec::new(),
                                false,
                                format!("observation_spawn_error={error}"),
                            ),
                        };
                    let effect_verified = spotlight_effect_verified(
                        mutation_ok,
                        observation_exit_code,
                        observation_complete,
                        &volumes,
                        enabled,
                    );
                    let evidence = super::causal_saga_receipt::SpotlightCompletionEvidence {
                        schema: "spotlight-completion-v2".into(),
                        correlation_id: job.submission.correlation_id,
                        requested_enabled: enabled,
                        command_exit_code,
                        command_succeeded: mutation_ok,
                        observation_exit_code,
                        volumes,
                        observation_complete,
                        effect_verified,
                        diagnostic: format!("{mutation_detail};{observation_detail}"),
                    };
                    let receipt_ok = super::causal_saga_receipt::persist_spotlight_completion(
                        &directory, &anchor, &action, &evidence, &key,
                    )
                    .is_ok();
                    if !receipt_ok {
                        tracing::error!("Spotlight terminal evidence could not be durably persisted; do not retry");
                    }
                    (effect_verified && receipt_ok, format!(
                        "spotlight_receipt_persisted={receipt_ok};effect_verified={effect_verified};correlation={}",
                        evidence.correlation_id,
                    ))
                } else {
                    (false, "invalid Spotlight action".into())
                }
            }
            #[cfg(test)]
            AsyncCommandKind::TestProgram(program) => async_command_result(
                std::process::Command::new(program)
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status(),
            ),
            #[cfg(test)]
            AsyncCommandKind::TestDelay(delay, success) => {
                std::thread::sleep(delay);
                (success, format!("test_delay_success={success}"))
            }
        };
        if completions
            .send(AsyncCommandCompletion {
                submission: job.submission,
                success,
                detail,
            })
            .is_err()
        {
            break;
        }
    }
}

/// Parse the independent `mdutil -a -s` observation. Every volume status
/// must be recognized and agree; empty, unknown or mixed output is not proof.
#[cfg_attr(not(test), allow(dead_code))]
fn parse_spotlight_indexing_status(
    output: &str,
) -> (
    Vec<super::causal_saga_receipt::SpotlightVolumeObservation>,
    bool,
    String,
) {
    use super::causal_saga_receipt::{SpotlightVolumeObservation, SpotlightVolumeState};
    let mut volumes = Vec::new();
    for line in output.lines().filter(|line| !line.trim().is_empty()) {
        let (volume, status) = line.split_once(':').unwrap_or((line, ""));
        let normalized = status.to_ascii_lowercase();
        let state = if normalized.contains("indexing enabled") {
            SpotlightVolumeState::Enabled
        } else if normalized.contains("indexing disabled") {
            SpotlightVolumeState::Disabled
        } else {
            SpotlightVolumeState::Unknown
        };
        volumes.push(SpotlightVolumeObservation {
            volume: volume.trim().chars().take(512).collect(),
            state,
        });
    }
    let complete = !volumes.is_empty()
        && volumes
            .iter()
            .all(|volume| volume.state != SpotlightVolumeState::Unknown);
    let detail = format!(
        "observed_volumes={};unknown_volumes={}",
        volumes.len(),
        volumes
            .iter()
            .filter(|volume| volume.state == SpotlightVolumeState::Unknown)
            .count()
    );
    (volumes, complete, detail)
}

fn spotlight_effect_verified(
    command_succeeded: bool,
    observation_exit_code: Option<i32>,
    observation_complete: bool,
    volumes: &[super::causal_saga_receipt::SpotlightVolumeObservation],
    requested_enabled: bool,
) -> bool {
    use super::causal_saga_receipt::SpotlightVolumeState;
    command_succeeded
        && observation_exit_code == Some(0)
        && observation_complete
        && !volumes.is_empty()
        && volumes.iter().all(|volume| {
            matches!(
                (&volume.state, requested_enabled),
                (SpotlightVolumeState::Enabled, true) | (SpotlightVolumeState::Disabled, false)
            )
        })
}

/// mdutil talks to Spotlight over XPC and can stall. Bound each child so one
/// stuck indexing request cannot permanently occupy the shared worker.
fn run_mdutil_bounded(args: &[&str]) -> std::io::Result<std::process::Output> {
    run_command_bounded("/usr/bin/mdutil", args, Duration::from_secs(30))
}

fn run_command_bounded(
    program: &str,
    args: &[&str],
    timeout: Duration,
) -> std::io::Result<std::process::Output> {
    use std::process::Stdio;
    let mut child = std::process::Command::new(program)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if child.try_wait()?.is_some() {
            return child.wait_with_output();
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "external command deadline exceeded",
            ));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn async_command_result(result: std::io::Result<std::process::ExitStatus>) -> (bool, String) {
    match result {
        Ok(status) => (
            status.success(),
            format!(
                "exit_status={:?},success={}",
                status.code(),
                status.success()
            ),
        ),
        Err(error) => (false, format!("spawn_error={error}")),
    }
}

fn bound_async_text(value: &str, max_chars: usize) -> String {
    value.chars().take(max_chars).collect()
}

type ReapJob = (Child, &'static str);

#[cfg(test)]
static REAPED_CHILD_PIDS: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<u32>>> =
    std::sync::OnceLock::new();

fn child_reaper_sender() -> std::io::Result<&'static Sender<ReapJob>> {
    static REAPER: std::sync::OnceLock<Option<Sender<ReapJob>>> = std::sync::OnceLock::new();

    REAPER
        .get_or_init(|| {
            let (tx, rx) = mpsc::channel::<ReapJob>();
            std::thread::Builder::new()
                .name("apollo-child-reaper".to_string())
                .spawn(move || {
                    while let Ok((mut child, label)) = rx.recv() {
                        let pid = child.id();
                        match child.wait() {
                            Ok(status) if !status.success() => tracing::warn!(
                                child_pid = pid,
                                command = label,
                                ?status,
                                "asynchronous child exited unsuccessfully"
                            ),
                            Err(error) => tracing::warn!(
                                child_pid = pid,
                                command = label,
                                %error,
                                "failed to reap asynchronous child"
                            ),
                            _ => {}
                        }
                        #[cfg(test)]
                        REAPED_CHILD_PIDS
                            .get_or_init(|| std::sync::Mutex::new(std::collections::HashSet::new()))
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .insert(pid);
                    }
                })
                .ok()
                .map(|_| tx)
        })
        .as_ref()
        .ok_or_else(|| std::io::Error::other("Apollo child reaper thread failed to start"))
}

/// Spawn a command without blocking the daemon and transfer its `Child` to a
/// dedicated waiter. Dropping `std::process::Child` does not reap it, so every
/// fire-and-forget command must use this helper (or wait explicitly).
pub fn spawn_reaped_command(
    program: &str,
    args: &[&str],
    label: &'static str,
) -> std::io::Result<u32> {
    // Start the waiter first: if thread creation fails, no unmanaged child is
    // launched. A disconnected sender is handled below by killing and waiting.
    let sender = child_reaper_sender()?;
    let child = std::process::Command::new(program).args(args).spawn()?;
    let pid = child.id();

    if let Err(error) = sender.send((child, label)) {
        let (mut orphan, _) = error.0;
        let _ = orphan.kill();
        let _ = orphan.wait();
        return Err(std::io::Error::new(
            std::io::ErrorKind::BrokenPipe,
            "Apollo child reaper stopped",
        ));
    }

    Ok(pid)
}

pub fn spawn_reaped_purge() -> bool {
    spawn_reaped_command("purge", &[], "purge").is_ok()
}

/// mdutil communicates with the Spotlight server via XPC (com.apple.spotlightserver).
/// There is no public or private framework function equivalent — MDSetIndexingEnabled
/// does not exist in the dyld shared cache on Apple Silicon macOS 15.
pub fn spotlight_set_indexing(enabled: bool) {
    let flag = if enabled { "on" } else { "off" };
    let _ = std::process::Command::new("/usr/bin/mdutil")
        .args(["-a", "-i", flag])
        .status();
}

// ── Tests ───────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {

    /// The marker has to be usable as an identity: never empty, never
    /// whitespace, and never silently absent.
    #[test]
    fn the_build_marker_is_always_a_usable_string() {
        let c = super::build_commit();
        assert!(!c.is_empty(), "build marker must never be empty");
        assert_eq!(c, c.trim(), "build marker must not carry whitespace");
        assert!(
            c == "unknown"
                || c.chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || "-._".contains(ch)),
            "unexpected characters in build marker: {c:?}"
        );
    }

    use super::*;
    use crate::engine::decision_ledger::{ActuatorDecisionOutcome, CycleDecisionEvents};

    #[test]
    fn spotlight_status_requires_independent_agreement_for_every_volume() {
        let enabled = "/: Indexing enabled.\n/System/Volumes/Data: Indexing enabled.\n";
        let disabled = "/: Indexing disabled.\n/System/Volumes/Data: Indexing disabled.\n";
        let (enabled_volumes, enabled_complete, _) = parse_spotlight_indexing_status(enabled);
        let (disabled_volumes, disabled_complete, _) = parse_spotlight_indexing_status(disabled);
        assert!(
            enabled_complete
                && spotlight_effect_verified(
                    true,
                    Some(0),
                    enabled_complete,
                    &enabled_volumes,
                    true
                )
        );
        assert!(
            disabled_complete
                && spotlight_effect_verified(
                    true,
                    Some(0),
                    disabled_complete,
                    &disabled_volumes,
                    false
                )
        );
        assert!(!spotlight_effect_verified(
            true,
            Some(0),
            enabled_complete,
            &enabled_volumes,
            false
        ));
        assert!(!spotlight_effect_verified(
            true,
            Some(0),
            disabled_complete,
            &disabled_volumes,
            true
        ));
        assert!(parse_spotlight_indexing_status("").0.is_empty());

        let (unknown, complete, _) = parse_spotlight_indexing_status(
            "/: Indexing enabled.\n/System/Volumes/Data: Error: unavailable.\n",
        );
        assert!(!complete);
        assert_eq!(unknown[1].volume, "/System/Volumes/Data");
        assert_eq!(
            unknown[1].state,
            super::super::causal_saga_receipt::SpotlightVolumeState::Unknown
        );
        assert!(!spotlight_effect_verified(
            true,
            Some(0),
            complete,
            &unknown,
            true
        ));

        let (mismatch, complete, _) = parse_spotlight_indexing_status(
            "/: Indexing enabled.\n/System/Volumes/Data: Indexing disabled.\n",
        );
        assert!(
            complete,
            "both statuses are known even though they disagree"
        );
        assert!(!spotlight_effect_verified(
            true,
            Some(0),
            complete,
            &mismatch,
            true
        ));
        assert!(
            !spotlight_effect_verified(false, Some(0), enabled_complete, &enabled_volumes, true),
            "successful observation cannot upgrade a failed mutation command"
        );
        assert!(!spotlight_effect_verified(
            true,
            None,
            enabled_complete,
            &enabled_volumes,
            true
        ));
    }

    #[test]
    fn bounded_command_captures_output_and_reaps_timeout_child() {
        let output = run_command_bounded(
            "/usr/bin/printf",
            &["spotlight-test"],
            Duration::from_secs(1),
        )
        .expect("controlled command should complete");
        assert!(output.status.success());
        assert_eq!(String::from_utf8_lossy(&output.stdout), "spotlight-test");

        let started = std::time::Instant::now();
        let error = run_command_bounded("/bin/sleep", &["2"], Duration::from_millis(25))
            .expect_err("long command must time out");
        assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "timeout must be bounded"
        );
    }

    #[test]
    fn compute_p95_matches_full_sort_reference() {
        let samples = [91, 4, 77, 12, 55, 55, 3, 99, 42, 88, 65, 21, 73];
        for len in 1..=samples.len() {
            let mut reference = samples[..len].to_vec();
            reference.sort_unstable();
            let idx = (((len - 1) as f64) * 0.95).round() as usize;
            assert_eq!(compute_p95(&samples[..len]), reference[idx] as f64);
        }
        assert_eq!(compute_p95(&[]), 0.0);
    }

    #[test]
    fn reaped_command_does_not_leave_a_waitable_child() {
        let pid = spawn_reaped_command("/usr/bin/true", &[], "test-true")
            .expect("spawn true through child reaper");
        let deadline = std::time::Instant::now() + Duration::from_secs(2);

        loop {
            let was_reaped = REAPED_CHILD_PIDS
                .get_or_init(|| std::sync::Mutex::new(std::collections::HashSet::new()))
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .contains(&pid);
            if was_reaped {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "child reaper did not collect /usr/bin/true within 2s"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn bounded_async_command_reports_pending_then_exact_failed_completion() {
        let commands = AsyncCommandQueue::new();
        let submission = commands
            .submit_test_program(
                "/usr/bin/false",
                "predictive_purge:test",
                "host",
                "test-async-command",
            )
            .expect("bounded queue accepts one test command");
        let pending = submission.pending_event(5);
        assert_eq!(pending.outcome, ActuatorDecisionOutcome::Pending);
        assert_eq!(pending.correlation_id, Some(submission.correlation_id));
        assert!(
            pending.asynchronous_command,
            "real async launch must be typed"
        );

        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        let completion = loop {
            let mut events = CycleDecisionEvents::default();
            commands.drain_decision_events(6, &mut events);
            if let Some(event) = events.as_slice().first() {
                break event.clone();
            }
            assert!(std::time::Instant::now() < deadline, "completion timed out");
            std::thread::sleep(Duration::from_millis(5));
        };

        assert_eq!(completion.outcome, ActuatorDecisionOutcome::Failed);
        assert!(
            completion.asynchronous_command,
            "worker's real completion must be typed"
        );
        assert_eq!(completion.correlation_id, pending.correlation_id);
        assert_eq!(completion.proposal.action_key, pending.proposal.action_key);
        assert_eq!(completion.proposal.target, pending.proposal.target);
        assert!(completion.detail.contains("exit"));
    }

    #[test]
    fn purge_handoff_rejects_an_expired_continuity_authority() {
        let identity = crate::engine::continuity::ContinuityIdentity {
            cycle: 1,
            daemon_epoch: 7,
            capability_revision: 11,
            monotonic_ms: 100,
        };
        let mut guardian = ContinuityGuardian::new(identity);
        let authority = guardian
            .corroborate_emergency(
                identity,
                crate::engine::continuity::EmergencyEvidence {
                    pressure_sample_fresh: true,
                    raw_pressure: 0.95,
                    kernel_critical: true,
                    memory_regime: crate::engine::memory_regime::MemoryRegimeEvidence {
                        regime: crate::engine::memory_regime::MemoryRegime::Crisis,
                        generation: 1,
                        confidence: 1.0,
                        normalized_score: 0.95,
                        swap_fraction_of_ram: 0.8,
                        swap_growth_fraction_per_minute: 0.02,
                        adverse_flow: true,
                        sustained: true,
                        vm_work_saturation: Some(1.0),
                    },
                    p_oom_30s: 0.95,
                },
            )
            .expect("corroborated emergency authority");
        let commands = AsyncCommandQueue::new();

        assert_eq!(
            commands.submit_purge(
                authority,
                identity,
                2_101,
                "continuity:emergency-purge",
                "host",
                "continuity-guardian",
                AsyncCommandMetric::ContinuityPurge,
            ),
            Err(AsyncCommandSubmitError::InvalidAuthority)
        );
    }

    #[test]
    fn shutdown_expires_inflight_command_and_ignores_late_completion() {
        let commands = AsyncCommandQueue::new();
        let submission = commands
            .submit_test_delay(
                Duration::from_millis(75),
                true,
                "predictive_purge:test",
                "host",
                "test-async-command",
            )
            .expect("bounded queue accepts delayed test command");

        let mut shutdown_events = CycleDecisionEvents::default();
        let stats = commands.finalize_shutdown(9, &mut shutdown_events);
        assert_eq!(stats.completed, 0);
        assert_eq!(stats.expired, 1);
        assert_eq!(shutdown_events.len(), 1);
        let expiry = &shutdown_events.as_slice()[0];
        assert_eq!(expiry.outcome, ActuatorDecisionOutcome::Expired);
        assert_eq!(expiry.correlation_id, Some(submission.correlation_id));
        assert_eq!(expiry.proposal.action_key, submission.action_key);
        assert_eq!(expiry.proposal.target, submission.target);

        std::thread::sleep(Duration::from_millis(125));
        let mut late_events = CycleDecisionEvents::default();
        let late_stats = commands.drain_decision_events(10, &mut late_events);
        assert_eq!(late_stats.completed, 0);
        assert!(late_events.is_empty());
    }

    #[test]
    fn shutdown_prefers_ready_exact_completion_over_expiry() {
        let commands = AsyncCommandQueue::new();
        let submission = commands
            .submit_test_program(
                "/usr/bin/false",
                "predictive_purge:test",
                "host",
                "test-async-command",
            )
            .expect("bounded queue accepts one test command");
        std::thread::sleep(Duration::from_millis(50));

        let mut shutdown_events = CycleDecisionEvents::default();
        let stats = commands.finalize_shutdown(10, &mut shutdown_events);
        assert_eq!(stats.completed, 1);
        assert_eq!(stats.failed, 1);
        assert_eq!(stats.expired, 0);
        assert_eq!(shutdown_events.len(), 1);
        let completion = &shutdown_events.as_slice()[0];
        assert_eq!(completion.outcome, ActuatorDecisionOutcome::Failed);
        assert_eq!(completion.correlation_id, Some(submission.correlation_id));
        assert!(completion.detail.contains("exit"));
    }

    #[test]
    fn unfreeze_outcome_emits_exact_reverted_blocked_and_failed_receipts() {
        let outcome = UnfreezeOutcome {
            applied_pids: vec![11],
            stale_pids: vec![12],
            failed_pids: vec![13],
            ..UnfreezeOutcome::default()
        };

        let events =
            unfreeze_outcome_events("unfreeze:pre_sleep", "pre-sleep-recovery", 8, &outcome);

        assert_eq!(events.len(), 3);
        assert_eq!(events.as_slice()[0].proposal.target, "pid:11");
        assert_eq!(
            events.as_slice()[0].outcome,
            ActuatorDecisionOutcome::Reverted
        );
        assert_eq!(events.as_slice()[1].proposal.target, "pid:12");
        assert_eq!(
            events.as_slice()[1].outcome,
            ActuatorDecisionOutcome::Blocked
        );
        assert_eq!(events.as_slice()[2].proposal.target, "pid:13");
        assert_eq!(
            events.as_slice()[2].outcome,
            ActuatorDecisionOutcome::Failed
        );
    }

    #[test]
    fn a_jetsam_restore_refusal_is_not_hidden_by_sigcont() {
        let mut outcome = UnfreezeOutcome {
            applied_pids: vec![7],
            ..UnfreezeOutcome::default()
        };
        record_jetsam_restore(
            &mut outcome,
            7,
            Err("memorystatus_control SET_PRIORITY pid=7 priority=9: errno=1".to_string()),
        );
        record_jetsam_restore(
            &mut outcome,
            8,
            Err("memorystatus_control SET_PRIORITY pid=8 priority=9: errno=10".to_string()),
        );
        outcome.applied_pids.push(8);
        record_jetsam_restore(&mut outcome, 9, Ok(()));

        let events = unfreeze_outcome_events("unfreeze:app", "unfreeze", 3, &outcome);
        assert_eq!(events.len(), 4);
        assert_eq!(
            events.as_slice()[0].outcome,
            ActuatorDecisionOutcome::Reverted
        );
        assert_eq!(
            events.as_slice()[2].outcome,
            ActuatorDecisionOutcome::Blocked
        );
        assert!(events.as_slice()[2].detail.contains("protected process"));
        assert!(events.as_slice()[2].detail.contains("errno=1"));
        assert_eq!(
            events.as_slice()[3].outcome,
            ActuatorDecisionOutcome::Failed
        );
        assert!(events.as_slice()[3].detail.contains("errno=10"));
        assert_eq!(outcome.applied_pids, vec![7, 8]);
        assert!(jetsam_restore_can_be_retried(42, 9));
        assert!(!jetsam_restore_can_be_retried(0, 9));
        assert!(!jetsam_restore_can_be_retried(42, -1));
    }

    #[test]
    fn test_should_unfreeze_ttl_path() {
        assert!(should_unfreeze(FREEZE_TTL_SECS + 1, 0.80, 0.80));
        assert!(should_unfreeze(FREEZE_TTL_SECS + 1, 0.80, 0.90));
    }

    #[test]
    fn test_should_unfreeze_pressure_recovery() {
        assert!(should_unfreeze(60, 0.80, 0.45));
        assert!(should_unfreeze(60, 0.80, 0.75));
        assert!(!should_unfreeze(60, 0.80, 0.77));
    }

    #[test]
    fn test_should_unfreeze_min_30s_guard() {
        assert!(!should_unfreeze(29, 0.80, 0.10));
        assert!(should_unfreeze(30, 0.80, 0.10));
    }

    #[test]
    fn test_should_unfreeze_high_pressure_at_freeze() {
        assert!(should_unfreeze(60, 1.0, 0.10));
        // 1.0 → 0.65 = delta 0.35, exceeds 0.05 threshold → should unfreeze
        assert!(should_unfreeze(60, 1.0, 0.65));
        // 1.0 → 0.96 = delta 0.04, below 0.05 AND 0.96 > 0.6 → should NOT unfreeze
        assert!(!should_unfreeze(60, 1.0, 0.96));
        assert!(should_unfreeze(FREEZE_TTL_SECS + 1, 1.0, 0.90));
    }

    #[test]
    fn test_should_unfreeze_zero_pressure_at_freeze() {
        assert!(!should_unfreeze(60, 0.0, 0.0));
        assert!(!should_unfreeze(60, 0.0, 0.10));
    }

    #[test]
    fn test_should_unfreeze_stale_at_2min() {
        assert!(should_unfreeze(120, 0.75, 0.74));
        assert!(!should_unfreeze(119, 0.75, 0.74));
        assert!(!should_unfreeze(120, 0.75, 0.75));
    }

    #[test]
    fn uncertain_birth_keeps_recovery_ownership() {
        assert!(!birth_proven_stale(10, Some(0), None, || false));
        assert!(birth_proven_stale(10, Some(0), None, || true));
        assert!(!birth_proven_stale(
            10,
            Some(0),
            Some((10, 0)),
            || unreachable!()
        ));
        assert!(birth_proven_stale(
            10,
            Some(0),
            Some((10, 1)),
            || unreachable!()
        ));
    }

    #[test]
    fn test_should_rotate_oldest() {
        assert!(should_rotate_oldest(60, 2));
        assert!(should_rotate_oldest(200, 5));
        assert!(!should_rotate_oldest(60, 1));
        assert!(!should_rotate_oldest(59, 2));
    }

    /// F3 — ABA race defense: unfreeze_pids_verified must return 0 (no SIGCONT
    /// issued) for a PID that is either dead or whose kernel start_sec does
    /// not match the stored FrozenEntry. Uses a very high PID unlikely to be
    /// live + a bogus start_sec so identity check always fails.
    /// [Gray & Reuter 1992 §11] crash recovery identity invariants.
    #[test]
    fn unfreeze_pids_verified_skips_dead_or_recycled_pid() {
        use crate::engine::types::{FreezeSource, FrozenEntry};
        let mut entries = HashMap::new();
        // PID 999_999 is virtually guaranteed not to exist; start_sec is a
        // bogus sentinel that won't match any live process's pbi_start_tvsec.
        entries.insert(
            999_999_u32,
            FrozenEntry {
                frozen_at: chrono::Utc::now(),
                source: FreezeSource::MainLoop,
                pressure_at_freeze: 0.8,
                process_name: Some("ghost-process".to_string()),
                start_sec: 1_u64,
                start_usec: Some(0),
                original_jetsam_priority: None,
            },
        );
        let outcome = unfreeze_pids_verified_outcome(&entries);
        assert_eq!(
            outcome.applied_count(),
            0,
            "unfreeze_pids_verified must skip dead/recycled PIDs (no SIGCONT sent)"
        );
        assert_eq!(outcome.stale_pids, vec![999_999]);
        assert!(outcome.failed_pids.is_empty());
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn frozen_recovery_rejects_legacy_even_with_same_name() {
        use crate::engine::types::{FreezeSource, FrozenEntry};
        let pid = std::process::id();
        let mut entries = HashMap::new();
        entries.insert(
            pid,
            FrozenEntry {
                frozen_at: chrono::Utc::now(),
                source: FreezeSource::MainLoop,
                pressure_at_freeze: 0.8,
                process_name: Some(ProcessIdentity::from_pid(pid).unwrap().name),
                start_sec: 0,
                start_usec: None,
                original_jetsam_priority: None,
            },
        );

        let outcome = unfreeze_pids_verified_outcome(&entries);
        assert_eq!(outcome.applied_count(), 0);
        assert_eq!(outcome.stale_pids, vec![pid]);
    }

    #[test]
    fn frozen_recovery_same_boot_roundtrip_and_legacy_rejection() {
        let entries = HashMap::from([(
            42,
            FrozenEntry {
                frozen_at: chrono::Utc::now(),
                source: FreezeSource::MainLoop,
                pressure_at_freeze: 0.8,
                process_name: Some("Editor".into()),
                start_sec: 500,
                start_usec: Some(0),
                original_jetsam_priority: Some(9),
            },
        )]);
        let snapshot = frozen_snapshot(&entries, Some(7));
        let json = serde_json::to_string(&snapshot).unwrap();
        let decode = || serde_json::from_str::<FrozenStatePersisted>(&json).unwrap();
        let restored = recover_frozen_snapshot(decode(), Some(7));
        assert_eq!(restored[&42].start_sec, 500);
        assert_eq!(restored[&42].start_usec, Some(0));
        assert_eq!(restored[&42].original_jetsam_priority, Some(9));
        assert!(recover_frozen_snapshot(decode(), Some(8)).is_empty());
        assert!(recover_frozen_snapshot(decode(), None).is_empty());

        let mut malformed = decode();
        malformed.frozen[0].start_usec = Some(1_000_000);
        assert!(recover_frozen_snapshot(malformed, Some(7)).is_empty());
        let mut duplicated = decode();
        duplicated.frozen.push(duplicated.frozen[0].clone());
        assert!(recover_frozen_snapshot(duplicated, Some(7)).is_empty());

        let legacy = serde_json::from_str(
            r#"{"frozen":[{"pid":42,"since":"2026-01-01T00:00:00Z","name":"Editor"}]}"#,
        )
        .unwrap();
        assert!(recover_frozen_snapshot(legacy, Some(7)).is_empty());
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn frozen_recovery_exact_birth_and_authority() {
        let pid = std::process::id();
        let current = ProcessIdentity::from_pid(pid).unwrap();
        let mut entry = FrozenEntry {
            frozen_at: chrono::Utc::now(),
            source: FreezeSource::MainLoop,
            pressure_at_freeze: 0.8,
            process_name: Some(current.name),
            start_sec: current.start_sec,
            start_usec: Some((current.start_usec + 1) % 1_000_000),
            original_jetsam_priority: None,
        };
        let outcome = unfreeze_pids_verified_outcome(&HashMap::from([(pid, entry.clone())]));
        assert_eq!(outcome.stale_pids, vec![pid]);
        assert_eq!(outcome.applied_count(), 0);

        entry.start_usec = Some(current.start_usec);
        let restored = recover_frozen_snapshot(
            frozen_snapshot(&HashMap::from([(pid, entry)]), Some(7)),
            Some(7),
        );
        assert_eq!(
            unfreeze_pids_verified_outcome_if(&restored, || false).applied_count(),
            0
        );
        assert_eq!(
            unfreeze_pids_verified_outcome(&restored).failed_pids,
            vec![pid]
        );
        assert!(unfreeze_pids_verified_outcome(&restored)
            .applied_pids
            .is_empty());
        // Live SIGCONT remains a test-only helper and must not target the
        // runner process: a self-signal races other tests that inspect threads.
        assert_eq!(
            unfreeze_pids_verified_outcome_if(&restored, || false).applied_count(),
            0
        );
    }

    #[test]
    fn reversible_jetsam_rejects_wrong_process_name_before_kernel_write() {
        let outcome = apply_reversible_background_jetsam(
            std::process::id(),
            Some("definitely-not-this-test-process"),
            Duration::from_secs(1),
            "test: wrong process identity",
            &mut crate::engine::continuity::ContinuityGuardian::new(Default::default()),
        )
        .expect("identity rejection is a normal stale outcome");
        assert_eq!(outcome, ReversibleJetsamOutcome::Stale);
    }

    #[test]
    fn reversible_jetsam_withholds_a_new_write_without_saga_permit() {
        let identity =
            crate::engine::process_identity::ProcessIdentity::from_pid(std::process::id())
                .expect("test process identity");
        let before = crate::engine::jetsam_control::get_priority(identity.pid);
        let outcome = apply_reversible_background_jetsam(
            identity.pid,
            Some(&identity.name),
            Duration::from_secs(1),
            "test: saga withhold",
            &mut crate::engine::continuity::ContinuityGuardian::new(Default::default()),
        );
        let after = crate::engine::jetsam_control::get_priority(identity.pid);
        assert_eq!(
            before, after,
            "withheld jetsam must not change the live band"
        );
        if before.is_none() {
            assert!(
                matches!(&outcome, Err(error) if error.contains("jetsam priority unreadable")),
                "unreadable priority must fail closed before any write: {outcome:?}"
            );
        } else if before == Some(crate::engine::jetsam_control::priority::BACKGROUND) {
            assert!(
                matches!(
                    outcome,
                    Ok(ReversibleJetsamOutcome::Refreshed | ReversibleJetsamOutcome::Unchanged)
                        | Err(_)
                ),
                "an existing background lease must not be rewritten: {outcome:?}"
            );
        } else {
            assert_eq!(outcome, Ok(ReversibleJetsamOutcome::Blocked));
        }
    }

    #[test]
    fn reversible_jetsam_helper_does_not_mediate_a_new_write() {
        let production = include_str!("daemon_helpers.rs")
            .split("pub fn apply_reversible_background_jetsam")
            .nth(1)
            .expect("jetsam helper")
            .split("pub fn parse_profile")
            .next()
            .expect("jetsam helper end");
        assert!(
            !production.contains("mediate("),
            "a new jetsam write must not reach the mediator without a saga permit"
        );
        assert!(production.contains("ReversibleJetsamOutcome::Blocked"));
    }

    /// Serialize sentinel tests — they share a global file path.
    fn sentinel_test_lock() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
        LOCK.get_or_init(|| std::sync::Mutex::new(()))
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    #[test]
    fn clean_shutdown_no_crash_detected() {
        let _guard = sentinel_test_lock();
        let path = crash_sentinel_path();
        let _ = fs::remove_file(path); // ensure clean state
        let crashed = detect_prior_crash();
        assert!(!crashed, "fresh start should not appear as crash");
        remove_crash_sentinel();
        assert!(
            !std::path::Path::new(path).exists(),
            "sentinel should be removed after clean shutdown"
        );
    }

    #[test]
    fn crash_leaves_sentinel_detected_on_next_start() {
        let _guard = sentinel_test_lock();
        let path = crash_sentinel_path();
        let _ = fs::remove_file(path); // clean state
                                       // Inject an aged sentinel: previous session "started" 120s ago.
        let aged = chrono::Utc::now() - chrono::Duration::seconds(120);
        let _ = fs::write(
            path,
            format!("{{\"pid\":1,\"started\":\"{}\"}}", aged.to_rfc3339()),
        );
        let crashed = detect_prior_crash(); // sees aged sentinel → real crash
        assert!(
            crashed,
            "aged sentinel (≥60s uptime) should be detected as crash"
        );
        remove_crash_sentinel();
    }

    #[test]
    fn fresh_sentinel_below_uptime_floor_not_a_crash() {
        let _guard = sentinel_test_lock();
        let path = crash_sentinel_path();
        let _ = fs::remove_file(path);
        // Inject a very fresh sentinel (just now) — uptime < 60s.
        let now = chrono::Utc::now();
        let _ = fs::write(
            path,
            format!("{{\"pid\":1,\"started\":\"{}\"}}", now.to_rfc3339()),
        );
        let crashed = detect_prior_crash();
        assert!(
            !crashed,
            "sentinel with <60s uptime should not be treated as a crash (likely startup failure or operator kill)"
        );
        remove_crash_sentinel();
    }

    #[test]
    fn remove_crash_sentinel_idempotent() {
        let _guard = sentinel_test_lock();
        remove_crash_sentinel();
        remove_crash_sentinel(); // must not panic
    }

    #[test]
    fn survival_checkpoint_is_private_and_loads_previous_when_primary_is_corrupt() {
        let unique = format!(
            "apollo-survival-checkpoint-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let directory = std::env::temp_dir().join(unique);
        fs::create_dir_all(&directory).unwrap();
        let path = directory.join("survival_evolution.json");
        let state = crate::engine::survival_evolution::SurvivalEvolutionPersisted::default();
        let writer = SurvivalEvolutionWriter::new(path.clone());

        assert!(writer.flush(state.clone(), Duration::from_secs(1)));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }

        let previous = survival_evolution_previous_path(&path);
        fs::write(&previous, serde_json::to_vec(&state).unwrap()).unwrap();
        fs::write(&path, b"{not-json").unwrap();
        assert_eq!(
            load_survival_evolution_state(
                &path,
                crate::engine::installation_identity::InstallationId::UNKNOWN,
                0,
                crate::engine::survival_evolution::SURVIVAL_CONTEXT_SCHEMA_VERSION,
            ),
            state
        );

        let _ = fs::remove_dir_all(directory);
    }

    /// Backpressure has to be visible before the expensive part, or it is
    /// only a way of finding out that work was wasted.
    ///
    /// The producer clones the engine's whole persisted state and the writer
    /// compacts it. `try_submit` did both and then discovered the slot was
    /// taken, so on a busy writer the daemon paid for a clone and a compaction
    /// every dirty cycle and threw them away. A reservation answers first.
    #[test]
    fn a_taken_slot_is_refused_before_any_state_is_built() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("survival_evolution.json");
        let (writer, _held_receiver) = SurvivalEvolutionWriter::paused_for_test(path);

        let first = writer
            .try_reserve_checkpoint()
            .expect("an idle writer grants its slot");
        assert!(
            writer.try_reserve_checkpoint().is_none(),
            "the second caller learns the writer is busy without building anything"
        );

        // Dropped without submitting: a caller that reserved and then found
        // nothing worth writing must not leave the writer wedged shut.
        drop(first);
        assert!(
            writer.try_reserve_checkpoint().is_some(),
            "an unused reservation releases the slot it was holding"
        );

        let _ = std::fs::remove_dir_all(directory);
    }

    #[test]
    fn survival_checkpoint_rejects_oversize_and_counts_a_bounded_channel_drop() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("survival_evolution.json");
        let (writer, _held_receiver) = SurvivalEvolutionWriter::paused_for_test(path);
        let state = crate::engine::survival_evolution::SurvivalEvolutionPersisted::default();

        assert!(writer.try_submit(state.clone()));
        assert!(!writer.try_submit(state));
        assert_eq!(writer.dropped_total(), 1);
    }

    fn compactable_survival_checkpoint_state(
    ) -> crate::engine::survival_evolution::SurvivalEvolutionPersisted {
        use crate::engine::decision_ledger::DecisionId;
        use crate::engine::survival_evolution::{
            DecisionDisposition, EpisodeClosure, IncidentFingerprint, IncidentKind,
            ProjectedDecision, SurvivalEpisode, SurvivalFrame, MAX_DECISIONS_PER_EPISODE,
            MAX_EPISODES, MAX_FRAMES,
        };

        let fingerprint = IncidentFingerprint {
            kind: IncidentKind::Memory,
            workload_hash: 1,
            feature_digest_q: 1,
        };
        let episodes = (1..=MAX_EPISODES)
            .map(|index| {
                let id = index as u64;
                let started_cycle = id * 10_000;
                SurvivalEpisode {
                    closed_identity: None,
                    id,
                    fingerprint,
                    capture_started_cycle: started_cycle,
                    incident_started_cycle: started_cycle,
                    last_observed_cycle: started_cycle + MAX_FRAMES as u64,
                    closed_cycle: Some(started_cycle + MAX_FRAMES as u64),
                    authority_eligible: false,
                    simulation_outcome: Default::default(),
                    health_at_start: None,
                    health_at_close: None,
                    recovery_started_mono_ms: None,
                    relapse_count: 0,
                    started_mono_ms: started_cycle,
                    closed_mono_ms: Some(started_cycle + MAX_FRAMES as u64),
                    peak_severity_q: 9_000,
                    frames: (0..MAX_FRAMES)
                        .map(|frame| SurvivalFrame {
                            capture_cycle: started_cycle + frame as u64,
                            monotonic_ms: started_cycle + frame as u64,
                            incident_mask: u16::from(frame == 0),
                            peak_severity_q: 9_000,
                            workload_hash: 1,
                            feature_digest_q: 1,
                        })
                        .collect(),
                    decisions: (0..MAX_DECISIONS_PER_EPISODE)
                        .map(|decision| ProjectedDecision {
                            decision_id: DecisionId(id * 1_000 + decision as u64),
                            disposition: DecisionDisposition::Applied,
                            authority_eligible: false,
                            proposed_cycle: started_cycle + 1,
                            observed_cycle: started_cycle + decision as u64 + 2,
                            observed_mono_ms: started_cycle + decision as u64 + 2,
                            survival_support: None,
                        })
                        .collect(),
                    model_advice: None,
                    recovery_summary: None,
                    closure: Some(EpisodeClosure::Closed),
                }
            })
            .collect();
        crate::engine::survival_evolution::SurvivalEvolutionPersisted {
            schema_version: 1,
            episodes,
            strategies: Vec::new(),
            ..Default::default()
        }
    }

    #[test]
    fn survival_checkpoint_writer_compacts_a_state_before_enqueue_and_write() {
        let state = compactable_survival_checkpoint_state();
        assert!(
            serde_json::to_vec(&state).unwrap().len()
                > crate::engine::survival_evolution::MAX_PERSISTED_STATE_BYTES
        );

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("survival_evolution.json");
        let (paused_writer, receiver) = SurvivalEvolutionWriter::paused_for_test(path.clone());
        assert!(paused_writer.try_submit(state.clone()));
        let SurvivalCheckpointCommand::Checkpoint(compacted) = receiver
            .recv_timeout(Duration::from_secs(1))
            .expect("compacted checkpoint")
        else {
            panic!("expected checkpoint command");
        };
        assert!(
            serde_json::to_vec(&compacted).unwrap().len()
                <= crate::engine::survival_evolution::MAX_PERSISTED_STATE_BYTES
        );

        let writer = SurvivalEvolutionWriter::new(path.clone());
        assert!(writer.flush(state, Duration::from_secs(1)));
        let bytes = fs::read(path).unwrap();
        assert!(bytes.len() <= crate::engine::survival_evolution::MAX_PERSISTED_STATE_BYTES);
        assert!(sanitize_persisted_json(&bytes).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn survival_checkpoint_loader_rejects_symlink_and_oversize_input() {
        use std::os::unix::fs::symlink;

        let directory = tempfile::tempdir().unwrap();
        let target = directory.path().join("target.json");
        let path = directory.path().join("survival_evolution.json");
        let state = crate::engine::survival_evolution::SurvivalEvolutionPersisted::default();
        fs::write(&target, serde_json::to_vec(&state).unwrap()).unwrap();
        symlink(&target, &path).unwrap();

        assert_eq!(
            load_survival_evolution_state(
                &path,
                crate::engine::installation_identity::InstallationId::UNKNOWN,
                0,
                crate::engine::survival_evolution::SURVIVAL_CONTEXT_SCHEMA_VERSION,
            ),
            crate::engine::survival_evolution::SurvivalEvolutionPersisted::default()
        );

        fs::remove_file(&path).unwrap();
        fs::write(
            &path,
            vec![b'x'; crate::engine::survival_evolution::MAX_PERSISTED_STATE_BYTES + 1],
        )
        .unwrap();
        assert_eq!(
            load_survival_evolution_state(
                &path,
                crate::engine::installation_identity::InstallationId::UNKNOWN,
                0,
                crate::engine::survival_evolution::SURVIVAL_CONTEXT_SCHEMA_VERSION,
            ),
            crate::engine::survival_evolution::SurvivalEvolutionPersisted::default()
        );
    }
}

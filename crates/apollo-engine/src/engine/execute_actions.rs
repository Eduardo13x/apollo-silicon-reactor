use crate::engine::sysctl_direct;
use crate::engine::sysctl_wal;
use std::collections::{HashMap, HashSet};

use chrono::Utc;

use crate::engine::active_coalition_envelope::CoalitionGuard;
use crate::engine::activity_sensor::PowerAssertionQuery;
use crate::engine::amx_detector;
use crate::engine::audit_types::{BlockReason, PolicyDecisionTrace};
use crate::engine::decision_ledger::{
    ActuatorDecisionEvent, ActuatorDecisionOutcome, CycleDecisionEvents,
};
use crate::engine::io_tiering::apply_io_tier;
// Switch-3: jetsam_control imports retired — production path now routes
// through mediator::JetsamEffector. Direct apply_apollo_policy/JetsamClass
// usage remains allowed only inside the typed effector + jetsam_control
// module itself.
use crate::engine::journal::append_journal_batch;
use crate::engine::mach_qos::{LatencyTier, MachQoSManager, ThreadTier, ThroughputTier};
use crate::engine::proc_taskinfo;
use crate::engine::process_identity::{self, ProcessIdentity};
use crate::engine::safety::{
    allowlisted_sysctls, allowlisted_sysctls_with_ranges, infrastructure_processes_cached,
    protected_processes_cached, ProtectionLevel,
};
use crate::engine::types::{CapabilityReport, JournalEntry, RootAction};

const BOOST_EFFECT_TTL: std::time::Duration = std::time::Duration::from_secs(12);
const THREAD_QOS_NICE_FALLBACK: i32 = -2;
const THREAD_QOS_FALLBACK_TTL: std::time::Duration = std::time::Duration::from_secs(12);

/// Native MachTier/TaskQoS/IO writes still lack a per-flavor recoverable
/// original XNU preimage and fsynced intent; NICE is the safe fallback lane.
fn boost_mach_physical_write_authorized(can_taskpolicy: bool, manager: bool) -> bool {
    const MACH_PREIMAGE_AND_FSYNCED_UNDO_READY: bool = false;
    can_taskpolicy && manager && MACH_PREIMAGE_AND_FSYNCED_UNDO_READY
}

#[cfg(test)]
mod pass21_boost_mach_undo_tests {
    use super::boost_mach_physical_write_authorized;
    #[test]
    fn pass21_boost_mach_requires_durable_preimage_not_just_task_port_capability() {
        assert!(
            !boost_mach_physical_write_authorized(true, true),
            "task port capability alone cannot authorize unjournaled XNU QoS mutation"
        );
        assert!(!boost_mach_physical_write_authorized(false, true));
        assert!(!boost_mach_physical_write_authorized(true, false));
    }
}

/// A successful PID-only write is a *possible* effect (and therefore an undo
/// obligation), not independent physical confirmation of the requested state.
/// Readback must also belong to the same kernel process incarnation.
fn native_receipt_authorizes_credit(
    write_accepted: bool,
    native_same_birth_match: Option<bool>,
) -> bool {
    write_accepted && native_same_birth_match == Some(true)
}

/// Independent PID+birth-guarded getpriority read. This is an acknowledgement
/// of the physical NICE value, not proof of speed/UX improvement, and unlike
/// the original setpriority return it cannot claim an Unknown as Applied.
/// Keep the write's separate EffectLedger undo when this returns None/false.
fn native_nice_matches_for_birth(pid: u32, birth: (u64, u64), requested: i32) -> Option<bool> {
    if birth.0 == 0
        || birth.1 >= 1_000_000
        || crate::engine::daemon_helpers::pid_start_time(pid) != birth
    {
        return None;
    }
    let observed = unsafe {
        *libc::__error() = 0;
        let value = libc::getpriority(libc::PRIO_PROCESS, pid);
        (value != -1 || *libc::__error() == 0).then_some(value)
    }?;
    (crate::engine::daemon_helpers::pid_start_time(pid) == birth).then_some(observed == requested)
}

fn should_use_thread_qos_nice_fallback(
    tier: ThreadTier,
    outcome: &crate::engine::mach_qos::ThreadQoSOutcome,
) -> bool {
    tier == ThreadTier::Interactive
        && !outcome.mutated
        && outcome.failure_kind() == Some(crate::engine::mach_qos::MachQoSFailureKind::Restricted)
        && outcome.diagnostics.terminal
            == crate::engine::mach_qos::MachQoSTerminal::TaskAccessFailed
}

fn record_boost_qos_effects(
    pid: u32,
    birth: (u64, u64),
    tier_applied: bool,
    task_qos_applied: bool,
) {
    if tier_applied {
        crate::engine::effect_ledger::record_global(
            crate::engine::effect_ledger::AppliedEffect::MachTier { pid },
            BOOST_EFFECT_TTL,
            birth,
            "boost: Foreground tier",
        );
    }
    if task_qos_applied {
        crate::engine::effect_ledger::record_global(
            crate::engine::effect_ledger::AppliedEffect::TaskQoS { pid },
            BOOST_EFFECT_TTL,
            birth,
            "boost: interactive task QoS",
        );
    }
}

/// Never start a new Boost while a same-numeric-PID native undo of another
/// process incarnation occupies ANY effect kind we are about to write. The
/// existing slot is an obligation to the old owner, not authority for the
/// recycled process. A same-birth refresh remains permitted.
fn boost_reversible_slots_admit_birth<T>(
    pid: u32,
    birth: (u64, u64),
    may_write_mach: bool,
    admit: impl FnOnce(&[crate::engine::effect_ledger::AppliedEffect], (u64, u64)) -> T,
) -> T {
    use crate::engine::effect_ledger::AppliedEffect;
    if may_write_mach {
        admit(
            &[
                AppliedEffect::Nice { pid, prior: 0 },
                AppliedEffect::MachTier { pid },
                AppliedEffect::TaskQoS { pid },
            ],
            birth,
        )
    } else {
        // Without an accessible task-policy manager the native Boost route
        // can only call setpriority. An unrelated old Mach obligation must
        // remain durable, but cannot veto this independent NICE write.
        admit(&[AppliedEffect::Nice { pid, prior: 0 }], birth)
    }
}

/// Set the nice value for a process via `setpriority(2)`.
/// Returns the prior nice value when the process priority actually changed.
/// `Ok(None)` means the target value was already present.
fn native_write_after_prewrite<T>(
    prewrite: impl FnOnce() -> anyhow::Result<()>,
    mutate: impl FnOnce() -> T,
) -> anyhow::Result<T> {
    prewrite()?;
    Ok(mutate())
}

#[cfg(test)]
mod pass21_native_prewrite_contract_tests {
    use super::*;

    #[test]
    fn pass21_failed_prewrite_fsync_must_not_reach_xnu_even_when_preimage_valid() {
        let mut mutates = 0usize;
        let failed = native_write_after_prewrite(
            || anyhow::bail!("durable prewrite sync failed"),
            || {
                mutates += 1;
                true
            },
        );
        assert!(failed.is_err());
        assert_eq!(mutates, 0, "failed WAL must veto the real native setter");
        let ok = native_write_after_prewrite(
            || Ok(()),
            || {
                mutates += 1;
                true
            },
        );
        assert!(ok.unwrap());
        assert_eq!(mutates, 1, "durable positive path remains reachable");
    }
}

#[cfg(test)]
fn set_nice(pid: u32, nice: i32, birth: (u64, u64)) -> anyhow::Result<Option<i32>> {
    set_nice_with_prewrite(pid, nice, birth, |_| Ok(()))
}

/// The physical preimage is captured with getpriority and durably journaled
/// BEFORE the kernel writes a new value. Callback failure rejects the syscall
/// and preserves any earlier WAL; a callback cannot manufacture native ACK.
fn set_nice_with_prewrite(
    pid: u32,
    nice: i32,
    birth: (u64, u64),
    prewrite: impl FnOnce(i32) -> anyhow::Result<()>,
) -> anyhow::Result<Option<i32>> {
    // A2 fix (round-3): skip zombies before setpriority. setpriority on a
    // zombie returns ESRCH which was previously silenced but still wasted a
    // syscall and polluted the error log path.
    if proc_taskinfo::is_zombie_pid(pid) {
        anyhow::bail!("setpriority({pid}, {nice}) skipped: zombie");
    }
    let current;
    unsafe {
        // getpriority may legitimately return -1; errno disambiguates it.
        *libc::__error() = 0;
        current = libc::getpriority(libc::PRIO_PROCESS, pid);
        if current == -1 && *libc::__error() != 0 {
            anyhow::bail!(
                "getpriority({}) failed: {}",
                pid,
                std::io::Error::last_os_error()
            );
        }
        if birth.0 == 0 || crate::engine::daemon_helpers::pid_start_time(pid) != birth {
            anyhow::bail!("process identity changed before setpriority for pid {pid}");
        }
        if current == nice {
            return Ok(None);
        }

        // errno must be cleared before setpriority — a return of -1 is
        // ambiguous because -1 is a valid priority.
        let rc = native_write_after_prewrite(
            || prewrite(current),
            || {
                if crate::engine::daemon_helpers::pid_start_time(pid) != birth {
                    return Err(anyhow::anyhow!(
                        "process identity changed after WAL sync before setpriority pid={pid}"
                    ));
                }
                *libc::__error() = 0;
                Ok(libc::setpriority(libc::PRIO_PROCESS, pid, nice))
            },
        )??;
        if rc == -1 && *libc::__error() != 0 {
            anyhow::bail!(
                "setpriority({}, {}) failed: {}",
                pid,
                nice,
                std::io::Error::last_os_error()
            );
        }
    }
    Ok(Some(current))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BoostNiceMutation {
    Applied { prior: i32 },
    AlreadySatisfied,
}

fn classify_boost_nice_result(
    result: anyhow::Result<Option<i32>>,
) -> anyhow::Result<BoostNiceMutation> {
    result.map(|prior| match prior {
        Some(prior) => BoostNiceMutation::Applied { prior },
        None => BoostNiceMutation::AlreadySatisfied,
    })
}

// Toggle Spotlight indexing via `mdutil -a -i on/off`.
//
// mdutil communicates with the Spotlight server via XPC (com.apple.spotlightserver).
// Spawned on a detached worker thread to (a) not block the daemon hot path
// and (b) actually reap the child instead of leaking a zombie. Previous
// `let _ = spawn()` left the Child to drop without `wait()`, accumulating
// zombies across the daemon's lifetime (xnu does NOT auto-reap dropped
// Child handles — Drop on `std::process::Child` is a no-op by design).
// ── Timeout wrappers for kernel syscalls that can block as root ──────────
//
// A1 fix (round-3): the previous implementation spawned one `thread::spawn`
// per timeout call and leaked it on timeout.  Over hours that produced
// thousands of detached zombies.  Replace with a single dedicated worker
// thread, spawned lazily on first use and fed via a mpsc request queue.
// On timeout, the caller abandons the response channel. The worker completes
// the request and compensates a late numeric mutation before accepting more
// work — only one worker total, no matter how many requests.

enum SysctlRequest {
    ReadNumeric {
        key: String,
        deadline: SysctlRequestDeadline,
        reply: std::sync::mpsc::Sender<Option<sysctl_direct::NumericSysctlValue>>,
    },
    TransactNumeric {
        key: String,
        deadline: SysctlRequestDeadline,
        before: sysctl_direct::NumericSysctlValue,
        requested: i64,
        reply: std::sync::mpsc::SyncSender<NumericSysctlTransaction>,
    },
    RecoverNumeric {
        key: String,
        original: i64,
        deadline: SysctlRequestDeadline,
        reply: std::sync::mpsc::SyncSender<NumericSysctlTransaction>,
    },
}

const SYSCTL_REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(500);

static SYSCTL_REQUEST_GENERATION: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// Wake/pause invalidates queued authority, not mutations already in the kernel.
pub fn invalidate_pending_sysctl_requests() {
    SYSCTL_REQUEST_GENERATION.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
}

struct SysctlRequestDeadline {
    expires_at: std::time::Instant,
    wall_started: std::time::SystemTime,
    generation: u64,
}

impl SysctlRequestDeadline {
    fn new() -> Self {
        Self {
            expires_at: std::time::Instant::now() + SYSCTL_REQUEST_TIMEOUT,
            wall_started: std::time::SystemTime::now(),
            generation: SYSCTL_REQUEST_GENERATION.load(std::sync::atomic::Ordering::Acquire),
        }
    }
    fn is_live(&self) -> bool {
        self.generation == SYSCTL_REQUEST_GENERATION.load(std::sync::atomic::Ordering::Acquire)
            && std::time::Instant::now() < self.expires_at
            // Instant can exclude sleep on some platforms. Forward/backward
            // wall-clock jumps fail closed; neither can extend this request.
            && self.wall_started.elapsed().is_ok_and(|elapsed| elapsed < SYSCTL_REQUEST_TIMEOUT)
    }
}

fn sysctl_channel() -> (
    std::sync::mpsc::SyncSender<SysctlRequest>,
    std::sync::mpsc::Receiver<SysctlRequest>,
) {
    std::sync::mpsc::sync_channel(1)
}

fn sysctl_request_tx() -> &'static std::sync::mpsc::SyncSender<SysctlRequest> {
    use std::sync::OnceLock;
    static TX: OnceLock<std::sync::mpsc::SyncSender<SysctlRequest>> = OnceLock::new();
    TX.get_or_init(|| {
        let (tx, rx) = sysctl_channel();
        std::thread::Builder::new()
            .name("apollo-sysctl-worker".to_string())
            .spawn(move || {
                // Dedicated serial worker. A stuck syscall only blocks this
                // single thread. At most one request waits, and enqueue never
                // blocks. Expired work cannot later become a kernel mutation.
                let mut owned = HashMap::new();
                let mut wal_owner = None;
                while let Ok(req) = rx.recv() {
                    match req {
                        SysctlRequest::ReadNumeric {
                            key,
                            deadline,
                            reply,
                        } => {
                            let value = deadline
                                .is_live()
                                .then(|| sysctl_direct::read_numeric(&key))
                                .flatten();
                            let _ = reply.send(value);
                        }
                        SysctlRequest::TransactNumeric {
                            key,
                            deadline,
                            before,
                            requested,
                            reply,
                        } => {
                            let Ok(wal) = reload_host_sysctl_wal(&mut wal_owner) else {
                                let _ = reply.send(NumericSysctlTransaction::WalBlocked);
                                continue;
                            };
                            transact_sysctl_with_wal(
                                wal,
                                &mut owned,
                                &key,
                                before,
                                requested,
                                || deadline.is_live(),
                                || sysctl_direct::read_numeric(&key),
                                |value, width| {
                                    sysctl_direct::write_numeric_result(&key, value, width)
                                },
                                |outcome| reply.send(outcome).is_ok(),
                            );
                        }
                        SysctlRequest::RecoverNumeric {
                            key,
                            original,
                            deadline,
                            reply,
                        } => {
                            let outcome = match reload_host_sysctl_wal(&mut wal_owner) {
                                Ok(wal) => recover_sysctl_worker_entry(
                                    wal,
                                    &owned,
                                    &key,
                                    Some(original),
                                    || deadline.is_live(),
                                    || sysctl_direct::read_numeric(&key),
                                    |value, width| {
                                        sysctl_direct::write_numeric_result(&key, value, width)
                                    },
                                ),
                                Err(_) => NumericSysctlTransaction::WalBlocked,
                            };
                            let _ = reply.send(outcome);
                        }
                    }
                }
            })
            .expect("failed to spawn apollo-sysctl-worker");
        tx
    })
}

/// Read a sysctl with 500ms timeout. Prevents `sysctlbyname` from blocking
/// the daemon loop indefinitely under kernel lock contention.
fn sysctl_read_numeric_with_timeout(key: &str) -> Option<sysctl_direct::NumericSysctlValue> {
    let (reply_tx, reply_rx) = std::sync::mpsc::channel();
    if sysctl_request_tx()
        .try_send(SysctlRequest::ReadNumeric {
            key: key.to_string(),
            deadline: SysctlRequestDeadline::new(),
            reply: reply_tx,
        })
        .is_err()
    {
        return None;
    }
    reply_rx.recv_timeout(SYSCTL_REQUEST_TIMEOUT).ok().flatten()
}

fn sysctl_numeric_transaction_with_timeout(
    key: &str,
    before: sysctl_direct::NumericSysctlValue,
    requested: i64,
) -> Option<NumericSysctlTransaction> {
    let (reply_tx, reply_rx) = std::sync::mpsc::sync_channel(0);
    if sysctl_request_tx()
        .try_send(SysctlRequest::TransactNumeric {
            key: key.to_string(),
            deadline: SysctlRequestDeadline::new(),
            before,
            requested,
            reply: reply_tx,
        })
        .is_err()
    {
        return None;
    }
    reply_rx.recv_timeout(SYSCTL_REQUEST_TIMEOUT).ok()
}

#[inline]
#[cfg(test)]
fn sysctl_postcondition_matches(
    requested: i64,
    observed: Option<sysctl_direct::NumericSysctlValue>,
) -> bool {
    observed.is_some_and(|observed| observed.value == requested)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NumericSysctlTransaction {
    Applied(sysctl_direct::NumericSysctlValue),
    NoOp,
    ReadFailed,
    PreconditionChanged,
    WriteFailed(i32),
    Uncertain(Option<sysctl_direct::NumericSysctlValue>),
    WalBlocked,
    RecoverySettled,
    RecoveryPending,
}

#[inline]
fn numeric_sysctl_transaction_confirmed(outcome: &NumericSysctlTransaction) -> bool {
    matches!(outcome, NumericSysctlTransaction::Applied(_))
}

fn numeric_sysctl_matches(
    expected: sysctl_direct::NumericSysctlValue,
    observed: Option<sysctl_direct::NumericSysctlValue>,
) -> bool {
    observed == Some(expected)
}

fn restore_numeric_sysctl_if_owned_with<Read, Write>(
    before: sysctl_direct::NumericSysctlValue,
    owned: sysctl_direct::NumericSysctlValue,
    mut read: Read,
    mut write: Write,
) -> bool
where
    Read: FnMut() -> Option<sysctl_direct::NumericSysctlValue>,
    Write: FnMut(i64, sysctl_direct::NumericSysctlWidth) -> bool,
{
    // There is no kernel CAS primitive for sysctl. Re-read immediately before
    // compensation and abstain if another writer has taken ownership.
    match read() {
        Some(observed) if observed.width != owned.width => return false,
        Some(observed) if observed != owned => return true,
        None => return false,
        _ => {}
    }
    write(before.value, before.width) && numeric_sysctl_matches(before, read())
}

fn reconcile_expired_numeric_outcome_with<Read, Write>(
    outcome: NumericSysctlTransaction,
    before: sysctl_direct::NumericSysctlValue,
    live: bool,
    mut read: Read,
    mut write: Write,
) -> NumericSysctlTransaction
where
    Read: FnMut() -> Option<sysctl_direct::NumericSysctlValue>,
    Write: FnMut(i64, sysctl_direct::NumericSysctlWidth) -> bool,
{
    if !live {
        if let NumericSysctlTransaction::Applied(owned) = outcome {
            if restore_numeric_sysctl_if_owned_with(before, owned, &mut read, &mut write) {
                return NumericSysctlTransaction::WriteFailed(libc::ETIMEDOUT);
            }
            crate::engine::lse_counters::LSE_COUNTERS.inc_mediator_postcondition_violation();
            return NumericSysctlTransaction::Uncertain(read());
        }
    }
    outcome
}

#[cfg(test)]
fn deliver_numeric_sysctl_transaction_with<Read, Write>(
    reply: std::sync::mpsc::Sender<NumericSysctlTransaction>,
    outcome: NumericSysctlTransaction,
    before: sysctl_direct::NumericSysctlValue,
    read: Read,
    write: Write,
) where
    Read: FnMut() -> Option<sysctl_direct::NumericSysctlValue>,
    Write: FnMut(i64, sysctl_direct::NumericSysctlWidth) -> bool,
{
    let Err(undelivered) = reply.send(outcome) else {
        return;
    };
    if let NumericSysctlTransaction::Applied(owned) = undelivered.0 {
        if !restore_numeric_sysctl_if_owned_with(before, owned, read, write) {
            crate::engine::lse_counters::LSE_COUNTERS.inc_mediator_postcondition_violation();
        }
    }
}

fn reload_host_sysctl_wal(
    owner: &mut Option<sysctl_wal::Wal>,
) -> std::io::Result<&mut sysctl_wal::Wal> {
    sysctl_wal::host_path_and_boot()
        .and_then(move |(path, boot)| {
            // Retain the exclusive lock for the worker lifetime. Reload after
            // each request because a failed directory sync is ambiguous.
            if let Some(wal) = owner {
                wal.reload(boot)?;
                return Ok(wal);
            }
            Ok(owner.insert(sysctl_wal::Wal::open(path, boot)?))
        })
        .inspect_err(|error| tracing::warn!(%error, "sysctl WAL unavailable; write withheld"))
}

pub(crate) fn startup_sysctl_recovery_keys() -> std::io::Result<Vec<(String, i64)>> {
    Ok(sysctl_wal::host_recovery_entries()?
        .into_iter()
        .map(|entry| {
            let original = entry.original();
            (entry.key, original)
        })
        .collect())
}

pub(crate) fn recover_sysctl_with_timeout(key: &str, original: i64) -> bool {
    let (reply, response) = std::sync::mpsc::sync_channel(0);
    if sysctl_request_tx()
        .try_send(SysctlRequest::RecoverNumeric {
            key: key.to_owned(),
            original,
            deadline: SysctlRequestDeadline::new(),
            reply,
        })
        .is_err()
    {
        return false;
    }
    response.recv_timeout(SYSCTL_REQUEST_TIMEOUT) == Ok(NumericSysctlTransaction::RecoverySettled)
}

fn recover_sysctl_worker_entry(
    wal: &mut sysctl_wal::Wal,
    owned: &HashMap<String, sysctl_wal::Intent>,
    key: &str,
    expected_original: Option<i64>,
    live: impl FnMut() -> bool,
    read: impl FnMut() -> Option<sysctl_direct::NumericSysctlValue>,
    write: impl FnMut(i64, sysctl_direct::NumericSysctlWidth) -> Result<(), i32>,
) -> NumericSysctlTransaction {
    let Some(entry) = wal.entry(key) else {
        return NumericSysctlTransaction::RecoverySettled;
    };
    if expected_original.is_some_and(|original| original != entry.original()) {
        return NumericSysctlTransaction::RecoveryPending;
    }
    // A stale recovery task must not unwind a newer successful local write.
    if owned.get(key) == Some(&entry) {
        return NumericSysctlTransaction::RecoverySettled;
    }
    let result = entry.recover(live, read, write);
    if result == sysctl_wal::Recovery::Pending {
        return NumericSysctlTransaction::RecoveryPending;
    }
    match wal.replace(key, None) {
        Ok(()) => {
            tracing::info!(key, ?result, "sysctl WAL recovery settled");
            NumericSysctlTransaction::RecoverySettled
        }
        Err(error) => {
            tracing::warn!(key, %error, "sysctl WAL recovery retirement failed");
            NumericSysctlTransaction::WalBlocked
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn transact_sysctl_with_wal(
    wal: &mut sysctl_wal::Wal,
    owned: &mut HashMap<String, sysctl_wal::Intent>,
    key: &str,
    before: sysctl_direct::NumericSysctlValue,
    requested: i64,
    mut live: impl FnMut() -> bool,
    mut read: impl FnMut() -> Option<sysctl_direct::NumericSysctlValue>,
    mut write: impl FnMut(i64, sysctl_direct::NumericSysctlWidth) -> Result<(), i32>,
    reply: impl FnOnce(NumericSysctlTransaction) -> bool,
) {
    if !live() {
        reply(NumericSysctlTransaction::WriteFailed(libc::ETIMEDOUT));
        return;
    }
    let previous = wal.entry(key);
    if previous
        .as_ref()
        .is_some_and(|entry| owned.get(key) != Some(entry))
    {
        reply(recover_sysctl_worker_entry(
            wal, owned, key, None, live, read, write,
        ));
        return;
    }
    let observed = read();
    if observed != Some(before) {
        reply(if observed.is_none() {
            NumericSysctlTransaction::ReadFailed
        } else {
            NumericSysctlTransaction::PreconditionChanged
        });
        return;
    }
    if let Some(entry) = &previous {
        if !entry.matches_request(before) {
            // A known live owner lost its last verified value. Do not let an
            // old baseline overwrite an independently changed value.
            if wal.replace(key, None).is_ok() {
                owned.remove(key);
                reply(NumericSysctlTransaction::RecoverySettled);
            } else {
                reply(NumericSysctlTransaction::WalBlocked);
            }
            return;
        }
    }
    if before.value == requested {
        reply(NumericSysctlTransaction::NoOp);
        return;
    }
    let initial = previous
        .as_ref()
        .map_or(before.value, sysctl_wal::Intent::original);
    let entry = sysctl_wal::Intent::new(key, initial, before, requested);
    if let Err(error) = wal.replace(key, Some(entry.clone())) {
        tracing::warn!(key, %error, "sysctl prewrite WAL failed");
        reply(NumericSysctlTransaction::WalBlocked);
        return;
    }
    owned.remove(key);
    let outcome = run_numeric_sysctl_transaction_while_live(
        before, requested, &mut live, &mut read, &mut write,
    );
    let outcome = reconcile_expired_numeric_outcome_with(
        outcome,
        before,
        live(),
        &mut read,
        |value, width| write(value, width).is_ok(),
    );
    let delivered = reply(outcome);
    if let NumericSysctlTransaction::Applied(after) = outcome {
        if delivered {
            owned.insert(key.to_owned(), entry);
            return;
        }
        if !restore_numeric_sysctl_if_owned_with(before, after, &mut read, |value, width| {
            write(value, width).is_ok()
        }) {
            crate::engine::lse_counters::LSE_COUNTERS.inc_mediator_postcondition_violation();
        }
    }
    // Neither an error nor a timeout answers whether XNU mutated. Only exact
    // readback of the immediate preimage allows restoring the previous WAL.
    if read() == Some(before) {
        if let Err(error) = wal.replace(key, previous.clone()) {
            tracing::warn!(key, %error, "sysctl WAL retained after uncertain retirement");
        } else if let Some(previous) = previous {
            owned.insert(key.to_owned(), previous);
        }
    }
}

/// Execute a numeric sysctl as one compare/write/verify transaction. The
/// dedicated worker owns compensation, so timeout cannot leave a late write
/// silently applied after the caller has abandoned its receipt.
fn run_numeric_sysctl_transaction_while_live<Live, Read, Write>(
    before: sysctl_direct::NumericSysctlValue,
    requested: i64,
    mut is_live: Live,
    read: Read,
    mut write: Write,
) -> NumericSysctlTransaction
where
    Live: FnMut() -> bool,
    Read: FnMut() -> Option<sysctl_direct::NumericSysctlValue>,
    Write: FnMut(i64, sysctl_direct::NumericSysctlWidth) -> Result<(), i32>,
{
    if !is_live() {
        return NumericSysctlTransaction::WriteFailed(libc::ETIMEDOUT);
    }
    run_numeric_sysctl_transaction_with(before, requested, read, |value, width| {
        if is_live() {
            write(value, width)
        } else {
            Err(libc::ETIMEDOUT)
        }
    })
}

fn run_numeric_sysctl_transaction_with<Read, Write>(
    before: sysctl_direct::NumericSysctlValue,
    requested: i64,
    mut read: Read,
    mut write: Write,
) -> NumericSysctlTransaction
where
    Read: FnMut() -> Option<sysctl_direct::NumericSysctlValue>,
    Write: FnMut(i64, sysctl_direct::NumericSysctlWidth) -> Result<(), i32>,
{
    let Some(live_before) = read() else {
        return NumericSysctlTransaction::ReadFailed;
    };
    if live_before != before {
        return NumericSysctlTransaction::PreconditionChanged;
    }
    if requested == before.value {
        return NumericSysctlTransaction::NoOp;
    }
    if let Err(errno) = write(requested, before.width) {
        return NumericSysctlTransaction::WriteFailed(errno);
    }

    let observed = read();
    let expected = sysctl_direct::NumericSysctlValue {
        value: requested,
        width: before.width,
    };
    if numeric_sysctl_matches(expected, observed) {
        return NumericSysctlTransaction::Applied(expected);
    }

    // A mismatching value may belong to another system component. Without a
    // kernel CAS primitive Apollo cannot prove ownership, so it must not write
    // `before` over that value.
    NumericSysctlTransaction::Uncertain(observed)
}

#[cfg(test)]
mod sysctl_wal_worker_tests {
    use super::sysctl_direct::{NumericSysctlValue, NumericSysctlWidth};
    use super::*;
    use std::cell::Cell;

    const KEY: &str = "net.inet.tcp.delayed_ack";
    const BOOT: u64 = 100;

    fn value(value: i64) -> NumericSysctlValue {
        NumericSysctlValue {
            value,
            width: NumericSysctlWidth::I32,
        }
    }

    #[test]
    fn sysctl_worker_replays_crash_after_mutation_and_retires_once() {
        let dir = tempfile::tempdir_in("/private/tmp").unwrap();
        let path = dir.path().join("undo.json");
        let native = Cell::new(value(1));
        {
            let mut wal = sysctl_wal::Wal::open(path.clone(), BOOT).unwrap();
            let crash = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                transact_sysctl_with_wal(
                    &mut wal,
                    &mut HashMap::new(),
                    KEY,
                    value(1),
                    2,
                    || true,
                    || Some(native.get()),
                    |val, width| {
                        let disk: serde_json::Value =
                            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
                        assert_eq!(disk["entries"][0]["before"], 1);
                        assert_eq!(disk["entries"][0]["requested"], 2);
                        native.set(NumericSysctlValue { value: val, width });
                        panic!("injected crash after native write before ACK");
                    },
                    |_| panic!("must never return an application receipt"),
                );
            }));
            assert!(crash.is_err());
            assert_eq!(native.get(), value(2));
        }
        let mut recovered = sysctl_wal::Wal::open(path, BOOT).unwrap();
        let writes = Cell::new(0);
        for _ in 0..2 {
            assert_eq!(
                recover_sysctl_worker_entry(
                    &mut recovered,
                    &HashMap::new(),
                    KEY,
                    Some(1),
                    || true,
                    || Some(native.get()),
                    |val, width| {
                        writes.set(writes.get() + 1);
                        native.set(NumericSysctlValue { value: val, width });
                        Ok(())
                    },
                ),
                NumericSysctlTransaction::RecoverySettled
            );
        }
        assert_eq!(native.get(), value(1));
        assert_eq!(writes.get(), 1);
        assert!(recovered.entry(KEY).is_none());
    }

    #[test]
    fn sysctl_worker_failed_prewrite_cannot_reach_setter() {
        let dir = tempfile::tempdir_in("/private/tmp").unwrap();
        let mut wal = sysctl_wal::Wal::open(dir.path().join("undo.json"), BOOT).unwrap();
        std::os::unix::fs::symlink("foreign", dir.path().join(".undo.json.new")).unwrap();
        transact_sysctl_with_wal(
            &mut wal,
            &mut HashMap::new(),
            KEY,
            value(1),
            2,
            || true,
            || Some(value(1)),
            |_, _| panic!("failed WAL must not call the setter"),
            |result| {
                assert_eq!(result, NumericSysctlTransaction::WalBlocked);
                true
            },
        );
        assert!(wal.entry(KEY).is_none());
    }

    #[test]
    fn sysctl_worker_abandoned_reply_keeps_original_chain_and_recovers_once() {
        let dir = tempfile::tempdir_in("/private/tmp").unwrap();
        let path = dir.path().join("undo.json");
        let mut wal = sysctl_wal::Wal::open(path.clone(), BOOT).unwrap();
        let native = Cell::new(value(1));
        let mut owned = HashMap::new();
        for (requested, heard) in [(2, true), (3, false)] {
            transact_sysctl_with_wal(
                &mut wal,
                &mut owned,
                KEY,
                native.get(),
                requested,
                || true,
                || Some(native.get()),
                |value, width| {
                    native.set(NumericSysctlValue { value, width });
                    Ok(())
                },
                |outcome| {
                    assert_eq!(outcome, NumericSysctlTransaction::Applied(value(requested)));
                    heard
                },
            );
            assert_eq!(native.get(), value(2));
        }
        let entry = wal.entry(KEY).unwrap();
        assert_eq!(entry.original(), 1);
        assert!(entry.matches_request(value(2)));
        assert_eq!(
            recover_sysctl_worker_entry(
                &mut wal,
                &owned,
                KEY,
                Some(1),
                || true,
                || Some(native.get()),
                |_, _| panic!("stale recovery cannot undo a new acknowledged write"),
            ),
            NumericSysctlTransaction::RecoverySettled
        );
        drop(wal);
        let mut restarted = sysctl_wal::Wal::open(path, BOOT).unwrap();
        assert_eq!(
            recover_sysctl_worker_entry(
                &mut restarted,
                &HashMap::new(),
                KEY,
                Some(1),
                || true,
                || Some(native.get()),
                |value, width| {
                    native.set(NumericSysctlValue { value, width });
                    Ok(())
                },
            ),
            NumericSysctlTransaction::RecoverySettled
        );
        assert_eq!(native.get(), value(1));
    }

    #[test]
    fn sysctl_worker_expiry_and_ambiguous_readback_never_supply_applied_credit() {
        let dir = tempfile::tempdir_in("/private/tmp").unwrap();
        let path = dir.path().join("undo.json");
        let mut wal = sysctl_wal::Wal::open(path, BOOT).unwrap();
        let remaining = Cell::new(2_u8);
        let mut owned = HashMap::new();
        transact_sysctl_with_wal(
            &mut wal,
            &mut owned,
            KEY,
            value(1),
            2,
            || {
                let n = remaining.get();
                remaining.set(n.saturating_sub(1));
                n > 0
            },
            || Some(value(1)),
            |_, _| panic!("generation lost after prewrite"),
            |outcome| {
                assert_eq!(
                    outcome,
                    NumericSysctlTransaction::WriteFailed(libc::ETIMEDOUT)
                );
                true
            },
        );
        assert!(wal.entry(KEY).is_none());
        let touched = Cell::new(false);
        transact_sysctl_with_wal(
            &mut wal,
            &mut owned,
            KEY,
            value(1),
            2,
            || true,
            || (!touched.get()).then_some(value(1)),
            |_, _| {
                touched.set(true);
                Ok(())
            },
            |outcome| {
                assert_eq!(outcome, NumericSysctlTransaction::Uncertain(None));
                true
            },
        );
        assert!(wal.entry(KEY).is_some());
        assert_eq!(
            recover_sysctl_worker_entry(
                &mut wal,
                &owned,
                KEY,
                Some(1),
                || true,
                || None,
                |_, _| panic!("no readback must preserve recovery obligation"),
            ),
            NumericSysctlTransaction::RecoveryPending
        );
        assert!(wal.entry(KEY).is_some());
    }
}

/// Aggregate counters returned by execute_actions so callers do not need to
/// hold a RuntimeMetrics lock during blocking I/O.
#[derive(Debug, Default)]
pub struct ExecuteOutcomes {
    pub boosts_applied: u64,
    pub throttles_applied: u64,
    pub freezes_applied: u64,
    pub unfreezes_applied: u64,
    pub paging_hints_applied: u64,
    pub sysctl_applied: u64,
    pub failures: u64,
    pub last_error: Option<String>,
    pub critical_background_skips: u64,
    pub invalid_sysctl_denied: u64,
    pub top_skipped: Vec<String>,
    pub throttle_reverted: u64,
    pub thread_qos_applied: u64,
    pub thread_qos_hot_routes: u64,
    pub thread_qos_cold_routes: u64,
    pub journal_rotations: u64,
    pub journal_rotation_failures: u64,
    /// PIDs that were successfully frozen (SIGSTOP sent) this cycle.
    /// Used by causal graph to record only new freeze actions, not all active frozen PIDs.
    pub newly_frozen_pids: Vec<u32>,
    /// PIDs that were successfully thawed (SIGCONT sent) this cycle.
    /// Consumed by `UnfreezeDecayModel::record_thaw` — the model needs exactly
    /// the set of pids whose post-thaw RSS should start being tracked.
    pub newly_unfrozen_pids: Vec<u32>,
    /// A3 + A5/D1 fix (round-3): per-PID identity snapshot captured at the
    /// moment of SIGSTOP.  Parallel to `newly_frozen_pids`.
    /// (PID, birth seconds, birth microseconds, original jetsam priority).
    pub newly_frozen_identity: Vec<(u32, u64, u64, Option<i32>)>,
    /// Per-action skip reason channel — set by `push_skip`, drained by the
    /// outer journal-write code so the journal entry records `success=false`
    /// with the actual skip reason instead of falsely claiming success.
    /// Reset to `None` at the start of every action iteration.
    pub last_skip: Option<String>,
    /// Boosts that reached execute and did not mutate the host.
    pub boosts_noop: u64,
    /// Audit traces for all intended actions.
    pub audit_traces: Vec<PolicyDecisionTrace>,
    /// Exact bounded proposal/receipt records for this execution batch.
    pub decision_events: CycleDecisionEvents,
}

impl ExecuteOutcomes {
    fn push_skip(&mut self, what: String) {
        // Channel the skip reason out to the per-action journal write.
        self.last_skip = Some(what.clone());
        if self.top_skipped.len() < 12 && !self.top_skipped.contains(&what) {
            self.top_skipped.push(what);
        }
    }
}

/// The same `"{name}:pid:{pid}"` identity the real actuator boundary stamps
/// onto every `ActuatorDecisionEvent` it emits. `pub(crate)` so
/// `janelia_metrics::correlate_and_propose` can recompute the identical
/// string for an opportunity's candidate and match it against a
/// `ResolvedDecisionEpisode::envelope.target` byte for byte, rather than
/// reimplementing this format and risking drift from the real one.
pub(crate) fn root_action_target(action: &RootAction) -> String {
    match action {
        RootAction::BoostProcess { pid, name, .. }
        | RootAction::ThrottleProcess { pid, name, .. }
        | RootAction::FreezeProcess { pid, name, .. }
        | RootAction::UnfreezeProcess { pid, name, .. }
        | RootAction::SetThreadQoS { pid, name, .. } => format!("{name}:pid:{pid}"),
        RootAction::SetMemorystatus { pid, priority, .. } => {
            format!("pid:{pid}:priority:{priority}")
        }
        RootAction::SetSysctl(action) => format!("{}={}", action.key(), action.value()),
        RootAction::ToggleSpotlight { enabled, .. } => {
            if *enabled {
                "enabled".to_string()
            } else {
                "disabled".to_string()
            }
        }
        RootAction::QuarantineDaemon { daemon, active, .. } => {
            format!("{daemon}:{}", if *active { "active" } else { "released" })
        }
    }
}

fn root_action_outcome(
    applied: bool,
    result: &anyhow::Result<()>,
    block_reason: Option<BlockReason>,
    skip: Option<&str>,
) -> ActuatorDecisionOutcome {
    if applied {
        return ActuatorDecisionOutcome::Applied;
    }
    if result.is_err() {
        return ActuatorDecisionOutcome::Failed;
    }
    if block_reason == Some(BlockReason::NoMutation)
        || skip.is_some_and(|detail| detail.contains("noop") || detail.contains("no-mutation"))
    {
        return ActuatorDecisionOutcome::NoOp;
    }
    if block_reason.is_some() || skip.is_some() {
        return ActuatorDecisionOutcome::Blocked;
    }
    ActuatorDecisionOutcome::NoOp
}

fn unfreeze_warmup_note(
    reason: &str,
    disposition: crate::engine::mach_qos::QoSAuditDisposition,
    error: Option<&str>,
) -> Option<String> {
    use crate::engine::mach_qos::QoSAuditDisposition;
    match disposition {
        QoSAuditDisposition::Failed => Some(format!(
            "{reason}; Mach warmup failed: {}",
            error.unwrap_or("Mach tier apply failed")
        )),
        QoSAuditDisposition::Blocked => {
            Some(format!("{reason}; Mach warmup blocked: protected process"))
        }
        QoSAuditDisposition::Applied | QoSAuditDisposition::NoOp => None,
    }
}

pub fn decision_event_for_root_action(
    action: &RootAction,
    outcome: ActuatorDecisionOutcome,
    detail: String,
) -> ActuatorDecisionEvent {
    decision_event_for_root_action_from(action, outcome, "actuation-broker", detail)
}

/// A queued process action whose pid/start no longer matches the live
/// process. Always a Blocked receipt. The candidate id stays on the event
/// when the queue still held a cognitive context; without one, the typed
/// intent is still reconstructed from the RootAction so the drop is not
/// anonymous.
pub fn identity_lost_before_dispatch_event(
    action: &RootAction,
    context: Option<crate::engine::cognitive_contract::CognitiveDecisionContext>,
) -> ActuatorDecisionEvent {
    let event = decision_event_for_root_action_from(
        action,
        ActuatorDecisionOutcome::Blocked,
        "pre-dispatch-safety",
        crate::engine::cognitive_model::IDENTITY_LOST_BEFORE_DISPATCH.to_string(),
    );
    match context {
        Some(context) => event.with_cognitive_context(context),
        None => event,
    }
}

pub fn decision_event_for_root_action_from(
    action: &RootAction,
    outcome: ActuatorDecisionOutcome,
    source: &str,
    detail: String,
) -> ActuatorDecisionEvent {
    let action_key = crate::engine::telemetry_medallion::actuator_action_key(action)
        .unwrap_or_else(|| format!("root:{}", action.action_class()));
    let event = ActuatorDecisionEvent::local(
        action_key,
        root_action_target(action),
        0,
        outcome,
        source,
        detail,
    );
    match crate::engine::cognitive_contract::UnifiedIntent::from_root_action(action) {
        Ok(intent) => event.with_unified_intent(intent),
        // Mechanical or legacy-inexpressible actions remain observable, but
        // cannot receive unified action-authority credit without a typed form.
        Err(_) => event,
    }
}

#[derive(Debug)]
enum FastUnfreezeResult {
    Applied,
    Stale(BlockReason),
    Failed(crate::engine::mediator::BlockReason),
}

fn unresolved_thaw(pid: u32, sec: u64, usec: u64) -> FastUnfreezeResult {
    if crate::engine::daemon_helpers::frozen_birth_definitively_stale(pid, sec, Some(usec)) {
        FastUnfreezeResult::Stale(BlockReason::PidRecycled)
    } else {
        FastUnfreezeResult::Failed(crate::engine::mediator::BlockReason::PreconditionViolated {
            which: "thaw identity unconfirmed; ownership retained".into(),
        })
    }
}

/// Coordinate the two mandatory ordering points of a freeze without heap
/// allocation: optional reversible preparation, then the authoritative
/// SIGSTOP. A failed stop compensates preparation before returning.
#[inline]
fn run_freeze_saga<Prepare, Stop, Restore>(
    mut prepare: Prepare,
    mut stop: Stop,
    mut restore: Restore,
) -> crate::engine::mediator::SagaReport<String>
where
    Prepare: FnMut() -> Result<bool, String>,
    Stop: FnMut() -> Result<(), String>,
    Restore: FnMut() -> Result<(), String>,
{
    crate::engine::mediator::run_saga(
        2,
        |step| match step {
            0 => prepare().map(|applied| {
                if applied {
                    crate::engine::mediator::SagaStep::Applied
                } else {
                    crate::engine::mediator::SagaStep::NoOp
                }
            }),
            1 => stop().map(|()| crate::engine::mediator::SagaStep::Applied),
            _ => unreachable!("freeze saga has exactly two steps"),
        },
        |step| match step {
            0 => restore(),
            _ => Ok(()),
        },
    )
}

/// A missing or invalid signal cannot justify bypassing a power assertion.
fn measured_freeze_crisis(pressure: f64, thrashing: f64) -> bool {
    (0.70..=1.0).contains(&pressure) || (thrashing.is_finite() && thrashing >= 10_000.0)
}

/// Execute a list of actions. Returns an [ExecuteOutcomes] accumulator that
/// the caller can merge into RuntimeMetrics **after** releasing any locks,
/// eliminating the need to hold locks across blocking I/O.
///
/// `memory_pressure` is the current kernel/compressor pressure in [0.0, 1.0]; at
/// or above 0.70 the per-PID power-assertion gate is bypassed so OOM-pressure
/// freezes can land even when a background app holds `PreventUserIdleSleep`.
/// Legacy permit-only entrypoint retained for source compatibility. A Saga
/// permit alone is insufficient here because this signature carries no
/// ContinuityGuardian; callers must use ActuationBroker::execute_permitted
/// with a guarded ActuationRequest instead.
#[allow(clippy::too_many_arguments)]
pub fn execute_permitted_action(
    permit: super::causal_saga_consumption::EffectPermit,
    action: RootAction,
    caps: &CapabilityReport,
    journal_path: &std::path::Path,
    frozen: &mut HashSet<u32>,
    learned_protected: &[String],
    learned_interactive: &[String],
    qos_mgr: Option<&std::sync::Arc<std::sync::Mutex<MachQoSManager>>>,
    async_commands: Option<&crate::engine::daemon_helpers::AsyncCommandQueue>,
    dry_run: bool,
    memory_pressure: f64,
    thrashing_score: f64,
    coalition_guard: Option<&CoalitionGuard<'_>>,
    cpu_pegged_fraction: f64,
) -> Result<ExecuteOutcomes, super::causal_saga::SagaError> {
    permit.authorize_action(&action)?;
    let _ = (
        caps,
        journal_path,
        frozen,
        learned_protected,
        learned_interactive,
        qos_mgr,
        async_commands,
        dry_run,
        memory_pressure,
        thrashing_score,
        coalition_guard,
        cpu_pegged_fraction,
    );
    Err(super::causal_saga::SagaError::InvalidEvidence)
}

#[allow(clippy::too_many_arguments)]
pub fn execute_actions(
    actions: Vec<RootAction>,
    caps: &CapabilityReport,
    journal_path: &std::path::Path,
    frozen: &mut HashSet<u32>,
    learned_protected: &[String],
    learned_interactive: &[String],
    // S4 cutover (2026-06-06): shared ownership via Arc<Mutex<_>> so
    // ThreadPolicyEffector / MachPolicyEffector can co-own the manager
    // through the mediator chokepoint. The 4 internal mgr.* sites below
    // lock under the short-guard discipline (CLAUDE.md "Mutex-guarded
    // sections must be short; drop guards before any syscall" — the
    // set_tier / set_thread_qos calls ARE the syscall, so each guard
    // wraps exactly 1-2 FFI calls and drops immediately).
    qos_mgr: Option<&std::sync::Arc<std::sync::Mutex<MachQoSManager>>>,
    _async_commands: Option<&crate::engine::daemon_helpers::AsyncCommandQueue>,
    dry_run: bool,
    memory_pressure: f64,
    thrashing_score: f64,
    coalition_guard: Option<&CoalitionGuard<'_>>,
    cpu_pegged_fraction: f64,
) -> ExecuteOutcomes {
    // This legacy public API has no Saga permit or Guardian parameter. Keep
    // its dry-run and unprivileged compatibility surface, but never let a
    // root caller use it as a second live actuator entrypoint. Production
    // privileged execution must enter through ActuationBroker (which checks
    // Guardian + durable Saga/restore authority) or execute_permitted_action.
    #[cfg(not(test))]
    let privileged_runtime = caps.is_root || unsafe { libc::geteuid() == 0 };
    // Unit tests exercise the legacy compatibility contract with synthetic
    // capability reports; the dedicated adversarial test sets is_root=true.
    #[cfg(test)]
    let privileged_runtime = caps.is_root;
    if privileged_runtime && !dry_run {
        let mut blocked = ExecuteOutcomes {
            last_error: Some("root live execution requires durable Saga authority".into()),
            ..ExecuteOutcomes::default()
        };
        for action in actions {
            blocked.decision_events.push(decision_event_for_root_action(
                &action,
                ActuatorDecisionOutcome::Blocked,
                "unauthorized-legacy-root-executor:durable-saga-required".into(),
            ));
            blocked.audit_traces.push(PolicyDecisionTrace {
                t: Utc::now(),
                cycle: 0,
                intended_action: action,
                decision_reason: crate::engine::audit_types::DecisionReason::PressureContext,
                applied: false,
                block_reason: Some(BlockReason::EpistemicHigh),
                pressure: memory_pressure as f32,
                swap_gb: 0.0,
                thrashing: thrashing_score as f32,
            });
        }
        return blocked;
    }
    execute_actions_authorized(
        actions,
        caps,
        journal_path,
        frozen,
        learned_protected,
        learned_interactive,
        qos_mgr,
        _async_commands,
        dry_run,
        memory_pressure,
        thrashing_score,
        coalition_guard,
        cpu_pegged_fraction,
    )
}

/// Internal actuator implementation. Callers must establish Guardian and
/// Saga authority before reaching this function; it is not a public bypass.
#[allow(clippy::too_many_arguments)]
pub(crate) fn execute_actions_authorized(
    actions: Vec<RootAction>,
    caps: &CapabilityReport,
    journal_path: &std::path::Path,
    frozen: &mut HashSet<u32>,
    learned_protected: &[String],
    learned_interactive: &[String],
    qos_mgr: Option<&std::sync::Arc<std::sync::Mutex<MachQoSManager>>>,
    _async_commands: Option<&crate::engine::daemon_helpers::AsyncCommandQueue>,
    dry_run: bool,
    memory_pressure: f64,
    thrashing_score: f64,
    coalition_guard: Option<&CoalitionGuard<'_>>,
    cpu_pegged_fraction: f64,
) -> ExecuteOutcomes {
    let protected = protected_processes_cached();
    // Only infrastructure (docker, postgres, redis, etc.) gets unconditional protection
    // at execution time. Dev runtimes (python, node, etc.) are filtered upstream by
    // behavioral_protection_score in the daemon — if they reach execute_actions,
    // they've already lost their behavioral gate.
    let critical_bg = infrastructure_processes_cached();
    let allowlist = allowlisted_sysctls();
    // Self-protection: never freeze/throttle/kill the daemon itself.
    let my_pid = std::process::id();
    // ML/AMX workloads: final safety net — never throttle or freeze inference processes.
    let ml_pids = amx_detector::ml_protected_pids();

    // Unified policy list for classify_protection(): learned_protected + learned_interactive.
    //
    // At execute time there is no foreground context, so learned_interactive patterns are
    // treated as unconditional skips (same as learned_protected).  Both are passed as
    // `policy_protected` to classify_protection(), which maps them to ProtectionLevel::Unconditional.
    // This is behaviorally identical to the previous three-step explicit check.
    let policy_all: Vec<String> = learned_protected
        .iter()
        .chain(learned_interactive.iter())
        .cloned()
        .collect();
    // Pre-build the Aho-Corasick matcher once for the entire execute_actions
    // loop. classify_protection() called below for every candidate action;
    // shared AC eliminates per-call `p.to_ascii_lowercase()` allocation in
    // Tier 3 substring scan. Built once even if loop body iterates ~50-200 times.
    let policy_all_ac = crate::engine::safety::cached_policy_protected_ac(&policy_all);

    let mut out = ExecuteOutcomes::default();
    // Batched journal buffer: entries are flushed in a single open/write/close
    // AFTER the main loop exits, so journaling never queues between actions
    // on the user-visible latency path.
    let mut pending_journal: Vec<JournalEntry> = Vec::with_capacity(16);

    // ── Fast-path unfreeze pre-pass ─────────────────────────────────────────
    //
    // The main loop below does ~5 syscalls (SIGCONT + taskpolicy I/O tier +
    // mach_qos + memorystatus + journal fsync) per action, serially. With N
    // frozen Chromium renderers that's ~N × 10–30 ms, dominated by the
    // synchronous journal append. During that window the user perceives the
    // LATER pids in the list as "still frozen" — the browser grey-tabs a
    // renderer long after SIGCONT would have resumed it.
    //
    // Deliver one verified SIGCONT to every UnfreezeProcess action before
    // slower restoration/bookkeeping. The old pre-pass used a name-only
    // check, ignored the syscall result, then sent SIGCONT a second time in
    // the main loop. Carry the receipt forward instead: this preserves low
    // tail latency while closing PID-reuse and double-signal races.
    //
    // References:
    // - [Dean & Barroso 2013] "The Tail at Scale" CACM §3 — keep
    //   latency-critical work off the serialized path where slow
    //   operations queue ahead of it.
    // - [POSA2] "Half-Sync/Half-Async" — fast synchronous dispatch
    //   decoupled from slower async bookkeeping.
    // - [Gray & Reuter 1992] §10 — journaling must not gate user-visible
    //   state transitions; log-after-apply is correct here because the
    //   kernel already owns the authoritative frozen state.
    let mut fast_unfreezes = HashMap::new();
    if !dry_run {
        for action in &actions {
            let RootAction::UnfreezeProcess {
                pid,
                name,
                start_sec,
                start_usec,
                ..
            } = action
            else {
                continue;
            };

            let result = if proc_taskinfo::is_zombie_pid(*pid) {
                FastUnfreezeResult::Stale(BlockReason::Zombie)
            } else if *start_sec == 0
                || !ProcessIdentity::from_pid(*pid).is_some_and(|identity| {
                    identity.start_usec == *start_usec
                        && identity.matches_exact(Some(name), *start_sec, *start_usec)
                })
            {
                crate::engine::lse_counters::LSE_COUNTERS.inc_pid_recycle_block();
                unresolved_thaw(*pid, *start_sec, *start_usec)
            } else {
                let effect = crate::engine::mediator::Effect::SigCont {
                    pid: *pid,
                    start_sec: *start_sec,
                };
                let precondition = crate::engine::mediator::PreCondition {
                    pid_identity: Some((*pid, *start_sec, *start_usec)),
                    ..Default::default()
                };
                match crate::engine::mediator::mediate(
                    &effect,
                    &precondition,
                    &crate::engine::mediator::SignalEffector,
                ) {
                    Ok(receipt) if receipt.applied_count > 0 => FastUnfreezeResult::Applied,
                    Ok(_) => unresolved_thaw(*pid, *start_sec, *start_usec),
                    Err(crate::engine::mediator::BlockReason::IdentityMismatch { .. }) => {
                        unresolved_thaw(*pid, *start_sec, *start_usec)
                    }
                    Err(crate::engine::mediator::BlockReason::OsError { errno, .. })
                        if errno == libc::ESRCH =>
                    {
                        FastUnfreezeResult::Stale(BlockReason::PidRecycled)
                    }
                    Err(error) => FastUnfreezeResult::Failed(error),
                }
            };
            fast_unfreezes.insert(*pid, result);
        }
    }

    // Start only after the fast restore pass, and never for a vetoed live
    // batch. The probe is scoped to this dispatch; no cross-cycle PID cache.
    let measured_crisis = measured_freeze_crisis(memory_pressure, thrashing_score);
    let mut assertion_query = if (dry_run || crate::engine::mediator::NEW_FREEZE_BLOCKER.is_none())
        && !measured_crisis
        && actions
            .iter()
            .any(|a| matches!(a, RootAction::FreezeProcess { .. }))
    {
        PowerAssertionQuery::start()
    } else {
        None
    };

    for action in actions {
        // Drain any leftover skip reason from prior iteration before running.
        out.last_skip = None;
        let mut before = None;
        let mut after = None;
        // Separate real kernel mutation from policy/journal acceptance. Dry-run
        // remains a successful simulation in the journal, but it must not feed
        // learning or the cross-cycle recently-applied cache.
        let mut action_applied = false;
        let mut receipt_detail = None;

        let decision_reason = match &action {
            RootAction::BoostProcess {
                decision_reason, ..
            }
            | RootAction::ThrottleProcess {
                decision_reason, ..
            }
            | RootAction::FreezeProcess {
                decision_reason, ..
            }
            | RootAction::UnfreezeProcess {
                decision_reason, ..
            }
            | RootAction::SetMemorystatus {
                decision_reason, ..
            }
            | RootAction::ToggleSpotlight {
                decision_reason, ..
            }
            | RootAction::QuarantineDaemon {
                decision_reason, ..
            }
            | RootAction::SetThreadQoS {
                decision_reason, ..
            } => decision_reason.clone(),
            RootAction::SetSysctl(s) => s.decision_reason().clone(),
        };

        let reason = match &action {
            RootAction::BoostProcess { reason, .. }
            | RootAction::ThrottleProcess { reason, .. }
            | RootAction::FreezeProcess { reason, .. }
            | RootAction::SetMemorystatus { reason, .. }
            | RootAction::ToggleSpotlight { reason, .. }
            | RootAction::QuarantineDaemon { reason, .. }
            | RootAction::SetThreadQoS { reason, .. }
            | RootAction::UnfreezeProcess { reason, .. } => reason.clone(),
            RootAction::SetSysctl(s) => s.reason().to_string(),
        };

        let mut block_reason = None;
        if dry_run {
            block_reason = Some(BlockReason::DryRun);
        }

        let result: anyhow::Result<()> = (|| {
            match &action {
                RootAction::BoostProcess {
                    pid,
                    name,
                    start_sec,
                    start_usec,
                    ..
                } => {
                    // Self-protection only — display-critical daemons (coreaudiod, Dock,
                    // mediaserverd) are in protected_processes for freeze/throttle safety, but
                    // must be BOOSTABLE. True OS-kernel processes (WindowServer, kernel_task)
                    // fail gracefully via is_sip_protected() in set_tier().
                    if *pid == my_pid || name.contains("apollo-optimizer") {
                        out.push_skip(format!("boost-protected:{name}:pid={pid}"));
                        block_reason = Some(BlockReason::ProtectedProcess);
                        return Ok(());
                    }
                    if !crate::engine::safety::acceleration_permitted(name) {
                        out.push_skip(format!("boost-forbidden:{name}"));
                        block_reason = Some(BlockReason::ProtectedProcess);
                        return Ok(());
                    }
                    // Inv#11 (2026-06-06): real start_sec verify closes the
                    // A-B-A window — previous `0,0` legacy fallback was a
                    // no-op tautology (verify always accepted, counter was
                    // perma-zero across 59 675 cycles). Producers populate
                    // start_sec at all Boost emit sites — see
                    // decide_actions.rs / local_policy_learning.rs sweep.
                    let mut boost_tier_disposition = None;
                    let mut boost_qos_failure: Option<String> = None;
                    let mut boost_qos_blocked = false;
                    let mut accepted_any_native_write = false;
                    if !ProcessIdentity::verify(*pid, Some(name), *start_sec, *start_usec) {
                        crate::engine::lse_counters::LSE_COUNTERS.inc_pid_recycle_block();
                        block_reason = Some(BlockReason::PidRecycled);
                        return Ok(());
                    }
                    let Some(_boost_native_slot_guard) = boost_reversible_slots_admit_birth(
                        *pid,
                        (*start_sec, *start_usec),
                        boost_mach_physical_write_authorized(
                            caps.can_taskpolicy,
                            qos_mgr.is_some(),
                        ),
                        crate::engine::effect_ledger::try_begin_global_actuator_slots,
                    ) else {
                        // The native PID may already have been recycled while
                        // an A-born undo is still pending. A B-born syscall
                        // would overwrite the old `(pid,kind)` rollback slot
                        // when recorded. Block before NICE/Mach/Task writes.
                        out.push_skip(format!("boost-undo-slot-unavailable:{name}:pid={pid}"));
                        if !dry_run {
                            crate::engine::lse_counters::LSE_COUNTERS
                                .inc_effect_decay_phantom_enroll_skipped();
                        }
                        block_reason = Some(BlockReason::EpistemicHigh);
                        return Ok(());
                    };
                    // FIX-4-v2 (2026-06-07): track whether the Mach
                    // `set_tier` syscall actually mutated state. The Round-2
                    // unconditional `record_global` call enrolled a
                    // PendingObservation even when caps.can_taskpolicy was
                    // false OR qos_mgr was None — a phantom-enrollment
                    // pathway that would assert
                    // SchedulingTier::Foreground post-state without any
                    // syscall having run. The consumer would then re-read
                    // the live tier, observe disagreement against a value
                    // we never set, and feed false-positive HP
                    // disagreements into the rollback trigger window.
                    let mut tier_syscall_ok = false;
                    let mut latency_syscall_ok = false;
                    let mut io_syscall_ok = false;
                    let mut nice_error = None;
                    if !dry_run {
                        if boost_mach_physical_write_authorized(
                            caps.can_taskpolicy,
                            qos_mgr.is_some(),
                        ) {
                            // Phase 2: direct Mach syscalls (~50µs vs ~5ms fork/exec).
                            // S4 cutover: short-guard Mutex lock per CLAUDE.md doctrine.
                            if let Some(arc) = qos_mgr.as_ref() {
                                let mut mgr = arc.lock().unwrap_or_else(|e| e.into_inner());
                                let (outcome, disposition) = mgr.set_tier_audited_if(
                                    *pid,
                                    crate::engine::mach_qos::SchedulingTier::Foreground,
                                    || ProcessIdentity::verify(*pid, None, *start_sec, *start_usec),
                                );
                                boost_tier_disposition = Some(disposition);
                                if disposition
                                    == crate::engine::mach_qos::QoSAuditDisposition::Failed
                                {
                                    boost_qos_failure =
                                        Some(outcome.error.clone().unwrap_or_else(|| {
                                            "Mach tier apply failed".to_string()
                                        }));
                                } else if disposition
                                    == crate::engine::mach_qos::QoSAuditDisposition::Blocked
                                {
                                    boost_qos_blocked = true;
                                }
                                let latency_outcome = mgr.set_latency_and_throughput_for_birth(
                                    *pid,
                                    LatencyTier::Interactive,
                                    ThroughputTier::High,
                                    (*start_sec, *start_usec),
                                );
                                if !latency_outcome.mutated {
                                    if latency_outcome
                                        .error
                                        .as_deref()
                                        .is_some_and(|error| error.contains("protected"))
                                    {
                                        boost_qos_blocked = true;
                                    } else if !latency_outcome.success
                                        && boost_qos_failure.is_none()
                                    {
                                        boost_qos_failure =
                                            Some(latency_outcome.error.clone().unwrap_or_else(
                                                || "task QoS apply failed".to_string(),
                                            ));
                                    }
                                }
                                let io_requested =
                                    crate::engine::io_tiering::IOTier::Interactive as i32;
                                let io_before = mgr.cached_io_tier(*pid);
                                io_syscall_ok = crate::engine::mach_qos::io_tier_counts_as_mutation(
                                    io_before,
                                    io_requested,
                                    mgr.set_io_tier_for_birth(
                                        *pid,
                                        io_requested,
                                        (*start_sec, *start_usec),
                                    ),
                                );
                                latency_syscall_ok = latency_outcome.mutated;
                                drop(mgr);
                                // Round-4 (2026-06-07): use `mutated` not
                                // `success`. set_tier returns success=true on
                                // cache-hit, permanently-blocked, sip-skip
                                // paths where NO task_policy_set syscall ran.
                                // Phantom enrollment of cached Brave Boosts
                                // would feed FIX-3-v2 unconditional HP forward
                                // and spurious-rollback zone_alpha during
                                // crisis. `mutated` is true only after
                                // KERN_SUCCESS from apply_task_policy.
                                tier_syscall_ok = outcome.mutated;
                            }
                        }
                        let mut nice_prior = None;
                        let mut nice_already_satisfied = false;
                        match classify_boost_nice_result(set_nice_with_prewrite(
                            *pid,
                            -10,
                            (*start_sec, *start_usec),
                            |prior| {
                                crate::engine::effect_ledger::arm_native_undo_prewrite_global(
                                    crate::engine::effect_ledger::AppliedEffect::Nice {
                                        pid: *pid,
                                        prior,
                                    },
                                    (*start_sec, *start_usec),
                                    "boost: renice -10",
                                )
                                .map_err(anyhow::Error::from)
                            },
                        )) {
                            Ok(BoostNiceMutation::Applied { prior }) => nice_prior = Some(prior),
                            Ok(BoostNiceMutation::AlreadySatisfied) => {
                                nice_already_satisfied = true;
                                crate::engine::effect_ledger::refresh_nice_global(
                                    *pid,
                                    BOOST_EFFECT_TTL,
                                    (*start_sec, *start_usec),
                                );
                            }
                            Err(error) => nice_error = Some(error),
                        }
                        accepted_any_native_write = tier_syscall_ok
                            || latency_syscall_ok
                            || io_syscall_ok
                            || nice_prior.is_some();
                        let native_tier_ack = (tier_syscall_ok || io_syscall_ok)
                            .then(|| {
                                crate::engine::mach_qos::MachQoSManager::native_tier_matches_for_birth(
                                    *pid,
                                    (*start_sec, *start_usec),
                                    crate::engine::mach_qos::SchedulingTier::Foreground,
                                )
                            })
                            .flatten();
                        let native_nice_ack = nice_prior.and_then(|_| {
                            native_nice_matches_for_birth(*pid, (*start_sec, *start_usec), -10)
                        });
                        let nice_confirmed_and_owned =
                            crate::engine::effect_ledger::commit_verified_native_effect(
                                nice_prior.is_some(),
                                native_nice_ack,
                                || {
                                    let Some(prior) = nice_prior else {
                                        return false;
                                    };
                                    let effect =
                                        crate::engine::effect_ledger::AppliedEffect::Nice {
                                            pid: *pid,
                                            prior,
                                        };
                                    crate::engine::effect_ledger::record_global(
                                        effect,
                                        BOOST_EFFECT_TTL,
                                        (*start_sec, *start_usec),
                                        "boost: renice -10",
                                    );
                                    crate::engine::effect_ledger::is_global_owner_for_birth(
                                        &effect,
                                        "boost: renice -10",
                                        (*start_sec, *start_usec),
                                    )
                                },
                            );
                        // Three QoS setters can return KERN_SUCCESS without
                        // an independently read effective policy. Only exact
                        // native NICE/category readback grants Applied; unknown
                        // latency/IO hints remain non-authoritative. The raw
                        // mutation flags still enroll durable rollback below.
                        action_applied |= native_receipt_authorizes_credit(
                            tier_syscall_ok || io_syscall_ok,
                            native_tier_ack,
                        ) || nice_confirmed_and_owned;
                        // Evolve iter-4 (2026-06-10): unified EffectLedger
                        // replaces the ad-hoc boost_ledger. Both side-effects
                        // of a boost (nice -10 + Foreground tier) are now
                        // recorded with their undo; reconcile_global reverts
                        // them once the process stops qualifying.
                        // NICE's fsynced provisional undo is already in
                        // EffectLedger. Unknown native readback MUST NOT
                        // refresh it into a new Applied parent or reset a
                        // previously revoked DecisionId.
                        record_boost_qos_effects(
                            *pid,
                            (*start_sec, *start_usec),
                            // I/O tier writes TASK_CATEGORY_POLICY too, so its
                            // mutation needs the same owned TTL undo.
                            tier_syscall_ok || io_syscall_ok,
                            latency_syscall_ok,
                        );
                        if !action_applied && nice_already_satisfied && boost_qos_failure.is_none()
                        {
                            out.push_skip(format!(
                                "boost-already-satisfied:{name}:pid={pid}:nice=-10"
                            ));
                        }
                    }
                    out.boosts_applied += (action_applied || dry_run) as u64;
                    if !dry_run && !action_applied {
                        if let Some(error) = boost_qos_failure {
                            anyhow::bail!(
                                "boost task-policy execution failed for {name}:pid:{pid}: {error}"
                            );
                        } else if accepted_any_native_write {
                            out.push_skip(format!(
                                "boost-physical-readback-unverified:{name}:pid:{pid}"
                            ));
                            block_reason = Some(BlockReason::EpistemicHigh);
                        } else if boost_qos_blocked
                            || matches!(
                                boost_tier_disposition,
                                Some(crate::engine::mach_qos::QoSAuditDisposition::Blocked)
                            )
                        {
                            out.push_skip(format!("protected process:{name}:pid={pid}"));
                            block_reason = Some(BlockReason::ProtectedProcess);
                        } else if !out
                            .last_skip
                            .as_deref()
                            .is_some_and(|skip| skip.starts_with("boost-already-satisfied:"))
                        {
                            out.push_skip(format!("boost-no-mutation:{name}:pid={pid}"));
                            out.boosts_noop = out.boosts_noop.saturating_add(1);
                            block_reason = Some(BlockReason::NoMutation);
                        } else {
                            out.boosts_noop = out.boosts_noop.saturating_add(1);
                            block_reason = Some(BlockReason::NoMutation);
                        }
                    }
                    // FIX-4-v2 (2026-06-07): phantom-enrollment guard.
                    // Only enroll a PendingObservation for the Hellerstein
                    // 2004 §9.3 effect-decay watchdog when the Mach
                    // mutation actually ran. Guard chain:
                    //   1. !dry_run               — no enrollment during simulate
                    //   2. caps.can_taskpolicy    — kernel API surface live
                    //   3. qos_mgr.is_some()      — manager wired into this path
                    //   4. tier_syscall_ok        — `set_tier` returned success
                    // Without (1-4) the consumer would re-read a tier we
                    // never set and emit a spurious effect_decay event,
                    // polluting the HP disagreement window that drives
                    // poke_rollback_guard_via_decay. The
                    // `effect_decay_phantom_enroll_skipped_total` counter
                    // surfaces every rejected enrollment so dashboards can
                    // separate "no signal because we didn't mutate" from
                    // "signal observed and accepted".
                    let phantom_guards_pass =
                        !dry_run && caps.can_taskpolicy && qos_mgr.is_some() && tier_syscall_ok;
                    if phantom_guards_pass {
                        // Round-4 (2026-06-07): gate `is_hp` on the carve-out
                        // DecisionReason. decide_actions has TWO intentional
                        // BoostProcess emissions targeting hard-protected
                        // names (DisplayPipeline → WindowServer/Dock/
                        // SystemUIServer; CompositorPriority → WindowServer
                        // high-CPU). These are NOT policy failures — they're
                        // cooperative carve-outs that the safety doctrine
                        // explicitly permits (see decide_actions.rs:888-891
                        // and :924-927). Marking them hard_protected would
                        // make FIX-3-v2 forward them to PolicyRollbackGuard
                        // as disagreements, inverting the signal: a
                        // successful intentional carve-out boost would log
                        // as "policy failure → revert zone_alpha".
                        let is_carveout = matches!(
                            decision_reason,
                            crate::engine::audit_types::DecisionReason::DisplayPipeline
                                | crate::engine::audit_types::DecisionReason::CompositorPriority
                        );
                        let is_hp = !is_carveout && crate::engine::safety::is_boost_forbidden(name);
                        crate::engine::effect_decay::record_global(
                            crate::engine::effect_decay::PendingObservation {
                                effect_id: 0,
                                pid: *pid,
                                birth: Some((*start_sec, *start_usec)),
                                kind: crate::engine::effect_decay::ObsKind::MachPolicy,
                                key: None,
                                // SchedulingTier::Foreground == 0 (first
                                // variant, see mach_qos.rs:271). Stable
                                // post-syscall encoding for the consumer's
                                // re-read via `MachQoSManager::current_tier`.
                                value_post: 0,
                                deadline: std::time::Instant::now()
                                    + crate::engine::effect_decay::DecayWatchdog::settle_window(),
                                hard_protected: is_hp,
                            },
                        );
                    } else if !dry_run {
                        // Only bump the skip counter for real (non-dry-run)
                        // cycles — dry-run skips are by-design and would
                        // otherwise saturate the counter.
                        crate::engine::lse_counters::LSE_COUNTERS
                            .inc_effect_decay_phantom_enroll_skipped();
                    }
                    if let Some(error) = nice_error {
                        return Err(error);
                    }
                }
                RootAction::ThrottleProcess {
                    pid,
                    name,
                    aggressive,
                    start_sec,
                    start_usec,
                    ..
                } => {
                    let mut throttle_disposition = None;
                    if *pid == my_pid {
                        return Ok(());
                    }
                    // Coalition guard: never throttle a PID whose coalition
                    // is in the active fg envelope (current + 5-min grace).
                    // Subprocesses of the user's active workflow stay
                    // unthrottled even when names drift across versions.
                    if coalition_guard
                        .map(|g| g.is_protected(*pid))
                        .unwrap_or(false)
                    {
                        block_reason = Some(BlockReason::ActiveCoalition);
                        return Ok(());
                    }
                    // CPU-saturation guard: when ≥80% of cores are pegged
                    // and memory pressure is still healthy (<0.75), throttling
                    // adds scheduler contention without easing the real
                    // bottleneck. Threshold pair derived from cpu_saturation.rs
                    // pegged_fraction ≥0.80 (one core idle) and the survival
                    // threshold above which freezes are mandatory regardless.
                    if cpu_pegged_fraction >= 0.80 && memory_pressure < 0.75 {
                        block_reason = Some(BlockReason::CpuSaturated);
                        return Ok(());
                    }
                    // Unified protection check: hard OS names + policy-learned + interactive.
                    // learned_interactive is treated as Unconditional at execute time because
                    // no foreground context is available here (see policy_all pre-computation).
                    // infra (infrastructure_processes) is intentionally excluded: critical_bg
                    // below handles infra with soft-throttle semantics, not a full skip.
                    match crate::engine::safety::classify_protection_canonical(
                        name,
                        &policy_all,
                        policy_all_ac.as_deref(),
                        false,
                    ) {
                        ProtectionLevel::Unconditional => {
                            out.push_skip(format!("protected:{name}"));
                            block_reason = Some(BlockReason::ProtectedProcess);
                            return Ok(());
                        }
                        ProtectionLevel::ConditionalForeground | ProtectionLevel::Unprotected => {}
                    }
                    // ML/AMX protection: never throttle inference workloads.
                    if ml_pids.contains(pid) {
                        out.push_skip(format!("ml-protected:{name}"));
                        block_reason = Some(BlockReason::MlProtected);
                        return Ok(());
                    }
                    // Validate PID identity with start-time (prevents A-B-A recycling).
                    if !ProcessIdentity::verify(*pid, Some(name), *start_sec, *start_usec) {
                        out.push_skip(format!("pid-recycled:{name}"));
                        block_reason = Some(BlockReason::PidRecycled);
                        return Ok(());
                    }
                    // PID-level Apple platform check: csops CS_PLATFORM_BINARY + path prefix.
                    if process_identity::is_apple_platform_process(*pid) {
                        out.push_skip(format!("apple-platform:{name}"));
                        block_reason = Some(BlockReason::ApplePlatform);
                        return Ok(());
                    }
                    let is_critical_bg = critical_bg.iter().any(|p| name.contains(p));
                    let aggressive = if is_critical_bg { false } else { *aggressive };
                    if is_critical_bg {
                        out.critical_background_skips += 1;
                        out.push_skip(format!("critical-bg:{name}"));
                        block_reason = Some(BlockReason::CriticalBackground);
                    }
                    let plan = crate::engine::io_tiering::throttle_plan(aggressive);
                    if !dry_run && caps.can_taskpolicy && plan.cpu_tier.is_some() {
                        // Phase 2: direct Mach syscalls for CPU tier routing.
                        // S4 cutover: short-guard Mutex lock.
                        //
                        // Only when the plan actually asks for a tier. A gentle
                        // throttle used to ask for `Normal`, which is what
                        // nearly every process already is, so the manager
                        // answered `NoOp`, nothing moved, and the journal wrote
                        // it down as a failed throttle - three syscalls spent
                        // requesting the status quo. See `throttle_plan`.
                        if let Some(arc) = qos_mgr.as_ref() {
                            let mut mgr = arc.lock().unwrap_or_else(|e| e.into_inner());
                            let sched_tier = crate::engine::mach_qos::SchedulingTier::Background;
                            // Audited, not the legacy wrapper. `set_tier`
                            // launders a task-policy syscall failure into
                            // `success: true, mutated: false` — indistinguishable
                            // from "the process was already in this tier". Over
                            // three weeks that made 1535 of 2854 journal entries
                            // carry no information: every ThrottleProcess landed
                            // as `success:false, before:null, after:null`, with
                            // 635 of them on one pid and 560 on another, and no
                            // way to tell a loop from a broken syscall.
                            let (tier_outcome, tier_disposition) =
                                mgr.set_tier_audited_if(*pid, sched_tier, || {
                                    ProcessIdentity::verify(*pid, None, *start_sec, *start_usec)
                                });
                            throttle_disposition = Some(tier_disposition);
                            let lat = if aggressive {
                                LatencyTier::Background
                            } else {
                                LatencyTier::Default
                            };
                            let thr = if aggressive {
                                ThroughputTier::Low
                            } else {
                                ThroughputTier::Default
                            };
                            let latency_outcome = mgr.set_latency_and_throughput_for_birth(
                                *pid,
                                lat,
                                thr,
                                (*start_sec, *start_usec),
                            );
                            let io_requested = plan.io_tier as i32;
                            let io_before = mgr.cached_io_tier(*pid);
                            let io_ok = crate::engine::mach_qos::io_tier_counts_as_mutation(
                                io_before,
                                io_requested,
                                mgr.set_io_tier_for_birth(
                                    *pid,
                                    io_requested,
                                    (*start_sec, *start_usec),
                                ),
                            );
                            action_applied |=
                                tier_outcome.mutated || latency_outcome.mutated || io_ok;
                            drop(mgr);
                        }
                    }
                    // I/O policy is applied only above through MachQoSManager,
                    // which owns a verified task port. There is no valid
                    // setpriority fallback for an arbitrary target PID.
                    out.throttles_applied += (action_applied || dry_run) as u64;
                    // Say which of the four it was, so the journal entry is
                    // evidence rather than a shrug. Only when nothing moved —
                    // an applied throttle already reports itself.
                    if !action_applied && !dry_run {
                        use crate::engine::mach_qos::QoSAuditDisposition as D;
                        if matches!(throttle_disposition, Some(D::Failed)) {
                            anyhow::bail!(
                                "throttle task-policy execution failed for {name}:pid:{pid}"
                            );
                        }
                        let detail = match throttle_disposition {
                            Some(D::Applied) => "applied",
                            Some(D::NoOp) => "already-in-tier",
                            Some(D::Blocked) => "task-policy-blocked",
                            Some(D::Failed) => "task-policy-failed",
                            // No tier was requested, so the I/O call is the
                            // only thing that could have moved and it did not.
                            // Previously this branch produced no detail at all,
                            // which is how a gentle throttle failed in silence.
                            None => "io-priority-refused",
                        };
                        out.push_skip(format!("throttle-{detail}:{name}"));
                    }
                }
                RootAction::FreezeProcess {
                    pid,
                    name,
                    start_sec,
                    start_usec,
                    ..
                } => {
                    if *pid == my_pid {
                        return Ok(());
                    }
                    // Coalition guard: never freeze a PID whose coalition is
                    // in the active fg envelope. Tabbing momentarily away
                    // from Antigravity to run `git status` does not strip
                    // its renderers of freeze immunity.
                    if coalition_guard
                        .map(|g| g.is_protected(*pid))
                        .unwrap_or(false)
                    {
                        out.push_skip(format!("active-coalition:{name}"));
                        block_reason = Some(BlockReason::ActiveCoalition);
                        return Ok(());
                    }
                    // CPU-saturation guard: when CPU is pegged but memory
                    // headroom is fine, freezing a background process moves
                    // its threads off the run queue but doesn't release any
                    // memory pressure (because there isn't any). The page
                    // residency stays, the freeze adds context-switch cost
                    // on resume, and the user perceives "system feels slow
                    // during CPU-heavy task". Skip with CpuSaturated.
                    if cpu_pegged_fraction >= 0.80 && memory_pressure < 0.75 {
                        out.push_skip(format!("cpu-saturated:{name}"));
                        block_reason = Some(BlockReason::CpuSaturated);
                        return Ok(());
                    }
                    // Unified protection check: hard OS names + infra + policy-learned + interactive.
                    // Unlike ThrottleProcess, infra (critical_bg) is included here because
                    // FreezeProcess treats infra as a full skip (not a soft-throttle path).
                    // learned_interactive is treated as Unconditional: no foreground context
                    // at execute time (see policy_all pre-computation above).
                    match crate::engine::safety::freeze_is_permitted(
                        name,
                        &policy_all,
                        policy_all_ac.as_deref(),
                    ) {
                        Ok(()) => {}
                        Err(crate::engine::safety::FreezeBlock::ProtectedProcess) => {
                            if critical_bg.iter().any(|p| name.contains(p)) {
                                out.critical_background_skips += 1;
                            }
                            out.push_skip(format!("protected:{name}"));
                            block_reason = Some(BlockReason::ProtectedProcess);
                            return Ok(());
                        }
                        Err(crate::engine::safety::FreezeBlock::CapabilityForbidden) => {
                            out.push_skip(format!("freeze-forbidden:{name}"));
                            block_reason = Some(BlockReason::ProtectedProcess);
                            return Ok(());
                        }
                    }
                    // ML/AMX protection: never freeze inference workloads.
                    if ml_pids.contains(pid) {
                        out.push_skip(format!("ml-protected:{name}"));
                        block_reason = Some(BlockReason::MlProtected);
                        return Ok(());
                    }
                    // Retain the actual birth before SIGSTOP, not a later PID lookup.
                    let Some(identity) = ProcessIdentity::from_pid(*pid).filter(|identity| {
                        identity.start_sec > 0
                            && identity.matches_exact(Some(name), *start_sec, *start_usec)
                    }) else {
                        block_reason = Some(BlockReason::PidRecycled);
                        return Ok(());
                    };
                    // PID-level Apple platform check: csops CS_PLATFORM_BINARY + path prefix.
                    if process_identity::is_apple_platform_process(*pid) {
                        out.push_skip(format!("apple-platform:{name}"));
                        block_reason = Some(BlockReason::ApplePlatform);
                        return Ok(());
                    }
                    if !dry_run {
                        if let Some(reason) = crate::engine::mediator::NEW_FREEZE_BLOCKER {
                            out.push_skip(reason.to_string());
                            block_reason = Some(BlockReason::CapabilityUnavailable);
                            return Ok(());
                        }
                    }
                    // Never freeze processes with active power assertions
                    // (audio playback, active downloads, background tasks).
                    //
                    // High-pressure bypass: at or above 0.70 kernel/compressor
                    // pressure the OOM risk outweighs interrupting a download
                    // or background task — without this, a single PID holding
                    // PreventUserIdleSleep blocks every freeze while swap climbs.
                    // Bypass per-PID assertion gate under physical crisis:
                    //   pressure ≥ 0.70 — RAM level critical
                    //   thrashing ≥ 10k — flow crisis (Gate C); compressor churning,
                    //                     OOM imminent regardless of assertion intent.
                    //   p_oom_30s ≥ 0.40 — hazard model predicts OOM within 30s.
                    // Mirror of UserContext::freeze_protected bypass conditions.
                    // [Nygard 2018] load shedding overrides politeness under overload;
                    // [Camacho 2007] predictive bypass catches crises before thrashing.
                    let p_oom_30s = crate::engine::shadow_signals::get_p_oom_30s();
                    let oom_bypass = p_oom_30s.is_some_and(|risk| (0.40..=1.0).contains(&risk));
                    if !measured_crisis && !oom_bypass {
                        let Some(busy) = assertion_query
                            .as_mut()
                            .and_then(PowerAssertionQuery::try_snapshot)
                        else {
                            out.push_skip(format!("assertion-unavailable:{name}"));
                            block_reason = Some(BlockReason::CapabilityUnavailable);
                            return Ok(());
                        };
                        if busy.contains(pid) {
                            out.push_skip(format!("assertion-active:{name}"));
                            block_reason = Some(BlockReason::AssertionActive);
                            return Ok(());
                        }
                    }
                    if dry_run {
                        // Simulate success without touching the process.
                        frozen.insert(*pid);
                        out.freezes_applied += 1;
                        out.newly_frozen_pids.push(*pid);
                        out.newly_frozen_identity.push((
                            *pid,
                            identity.start_sec,
                            identity.start_usec,
                            None,
                        ));
                    } else {
                        // A2/A4 fix (round-3): skip zombies before SIGSTOP. SIGSTOP on
                        // a zombie is a kernel no-op that still burns a syscall.
                        if proc_taskinfo::is_zombie_pid(*pid) {
                            out.push_skip(format!("zombie:{name}"));
                            block_reason = Some(BlockReason::Zombie);
                            return Ok(());
                        }
                        // A5/D1: capture the original jetsam priority BEFORE we demote
                        // the PID to BACKGROUND.  Saved on the FrozenEntry (propagated
                        // via ExecuteOutcomes::newly_frozen_identity) so unfreeze can
                        // restore the exact original value instead of blanket-setting
                        // Interactive (which previously lost AUDIO / VITAL).
                        let captured_priority = if caps.can_memorystatus {
                            crate::engine::jetsam_control::get_priority(*pid)
                        } else {
                            None
                        };
                        // Freeze is Apollo's only destructive multi-step action:
                        // prepare the jetsam tier, then issue SIGSTOP. Run both
                        // through the mediator's allocation-free saga harness so
                        // a failed SIGSTOP restores the exact prior jetsam value.
                        // Advisory I/O demotion happens only after commit and
                        // therefore cannot leave a partial action behind.
                        let start_sec = &identity.start_sec;
                        let freeze_saga = run_freeze_saga(
                            || -> Result<bool, String> {
                                // Without an exact prior value there is no safe
                                // compensation, so leave this optional step a no-op.
                                if !caps.can_memorystatus || captured_priority.is_none() {
                                    return Ok(false);
                                }
                                let effect = crate::engine::mediator::Effect::SetJetsamTier {
                                    pid: *pid,
                                    start_sec: *start_sec,
                                    tier: crate::engine::mediator::JetsamTierKind::Background,
                                };
                                let precondition = crate::engine::mediator::PreCondition {
                                    pid_identity: Some((*pid, *start_sec, *start_usec)),
                                    ..Default::default()
                                };
                                match crate::engine::mediator::mediate(
                                    &effect,
                                    &precondition,
                                    &crate::engine::mediator::JetsamEffector,
                                ) {
                                    Ok(receipt) => Ok(receipt.applied_count > 0),
                                    // Jetsam preparation is opportunistic. A
                                    // blocked preparation must not prevent the
                                    // independently-safe SIGSTOP operation.
                                    Err(_) => Ok(false),
                                }
                            },
                            || -> Result<(), String> {
                                if !identity.is_still_valid() {
                                    return Err(format!(
                                        "process identity changed before SIGSTOP for pid {pid}"
                                    ));
                                }
                                let effect = crate::engine::mediator::Effect::SigStop {
                                    pid: *pid,
                                    start_sec: *start_sec,
                                };
                                let precondition = crate::engine::mediator::PreCondition {
                                    pid_identity: Some((*pid, *start_sec, *start_usec)),
                                    ..Default::default()
                                };
                                match crate::engine::mediator::mediate(
                                    &effect,
                                    &precondition,
                                    &crate::engine::mediator::SignalEffector,
                                ) {
                                    Ok(receipt) if receipt.applied_count > 0 => Ok(()),
                                    Ok(_) => {
                                        Err(format!("SIGSTOP produced no mutation for pid {pid}"))
                                    }
                                    Err(error) => {
                                        Err(format!("SIGSTOP failed for pid {pid}: {error:?}"))
                                    }
                                }
                            },
                            || -> Result<(), String> {
                                if let Some(priority) = captured_priority {
                                    let effect = crate::engine::mediator::Effect::SetJetsamTier {
                                        pid: *pid,
                                        start_sec: *start_sec,
                                        tier: crate::engine::mediator::JetsamTierKind::Exact(
                                            priority,
                                        ),
                                    };
                                    let precondition = crate::engine::mediator::PreCondition {
                                        pid_identity: Some((*pid, *start_sec, *start_usec)),
                                        ..Default::default()
                                    };
                                    crate::engine::mediator::mediate(
                                        &effect,
                                        &precondition,
                                        &crate::engine::mediator::JetsamEffector,
                                    )
                                    .map(|_| ())
                                    .map_err(|error| {
                                        format!(
                                            "restore jetsam priority {priority} for pid {pid} failed: {error:?}"
                                        )
                                    })
                                } else {
                                    Ok(())
                                }
                            },
                        );

                        if !freeze_saga.committed() {
                            let (failed_step, apply_error) = freeze_saga
                                .apply_failure()
                                .map(|(step, error)| (step, error.as_str()))
                                .unwrap_or((usize::MAX, "invalid saga configuration"));
                            if let Some((compensation_step, compensation_error)) =
                                freeze_saga.compensation_failure()
                            {
                                if let Some(prior) = captured_priority {
                                    crate::engine::effect_ledger::record_global(
                                        crate::engine::effect_ledger::AppliedEffect::JetsamPriority {
                                            pid: *pid,
                                            prior,
                                        },
                                        std::time::Duration::ZERO,
                                        (*start_sec, *start_usec),
                                        "freeze-saga: retry jetsam compensation",
                                    );
                                }
                                anyhow::bail!(
                                    "freeze saga {:?}: step {} failed: {}; compensation step {} failed: {}",
                                    freeze_saga.state(),
                                    failed_step,
                                    apply_error,
                                    compensation_step,
                                    compensation_error
                                );
                            }
                            anyhow::bail!(
                                "freeze saga {:?}: step {} failed: {}",
                                freeze_saga.state(),
                                failed_step,
                                apply_error
                            );
                        }

                        action_applied = freeze_saga.applied_step(1);
                        if action_applied {
                            // Post-commit advisory: this affects only resume
                            // behavior and is safe to retry or omit.
                            if caps.can_taskpolicy {
                                apply_io_tier(*pid, crate::engine::io_tiering::IOTier::Passive);
                            }
                            if freeze_saga.applied_step(0) {
                                let is_hp = crate::engine::safety::hard_protected_contains(name);
                                crate::engine::effect_decay::record_global(
                                    crate::engine::effect_decay::PendingObservation {
                                        effect_id: 0,
                                        pid: *pid,
                birth: Some((*start_sec, *start_usec)),
                                        kind: crate::engine::effect_decay::ObsKind::JetsamTier,
                                        key: None,
                                        value_post: crate::engine::jetsam_control::priority::BACKGROUND as i64,
                                        deadline: std::time::Instant::now()
                                            + crate::engine::effect_decay::DecayWatchdog::settle_window(),
                                        hard_protected: is_hp,
                                    },
                                );
                            }
                            frozen.insert(*pid);
                            out.freezes_applied += 1;
                            out.newly_frozen_pids.push(*pid);
                            out.newly_frozen_identity.push((
                                *pid,
                                *start_sec,
                                identity.start_usec,
                                captured_priority,
                            ));
                        }
                    }
                }
                RootAction::UnfreezeProcess {
                    pid,
                    start_sec,
                    start_usec,
                    ..
                } => {
                    if dry_run {
                        // Simulate success without touching the process.
                        frozen.remove(pid);
                        out.unfreezes_applied += 1;
                        out.throttle_reverted += 1;
                        out.newly_unfrozen_pids.push(*pid);
                    } else {
                        match fast_unfreezes.remove(pid) {
                            Some(FastUnfreezeResult::Applied) => {}
                            Some(FastUnfreezeResult::Stale(reason)) => {
                                // The frozen entry belongs to a process that exited
                                // or a prior occupant of this numeric PID. Remove the
                                // stale ownership without signalling the live process.
                                frozen.remove(pid);
                                block_reason = Some(reason);
                                return Ok(());
                            }
                            Some(FastUnfreezeResult::Failed(error)) => {
                                anyhow::bail!("verified SIGCONT failed for pid {pid}: {error:?}")
                            }
                            None => {
                                anyhow::bail!("missing fast-unfreeze receipt for pid {pid}")
                            }
                        }

                        action_applied = true;
                        // Restore I/O tier to Standard on unfreeze.
                        let still_current =
                            || ProcessIdentity::verify(*pid, None, *start_sec, *start_usec);
                        if caps.can_taskpolicy && still_current() {
                            apply_io_tier(*pid, crate::engine::io_tiering::IOTier::Standard);
                            // Warmup boost: temporary Foreground QoS burst accelerates
                            // working-set reload from the compressor on resume.
                            // Next cycle re-evaluates and may demote back.
                            // [Ousterhout 2013 "Scheduling for Reduced Tail Latency" OSDI;
                            //  iOS app resume — foreground pulse for fast working-set reload]
                            // S4 cutover: short-guard Mutex lock.
                            if let Some(arc) = qos_mgr.as_ref() {
                                let mut mgr = arc.lock().unwrap_or_else(|e| e.into_inner());
                                let (outcome, disposition) = mgr.set_tier_audited_if(
                                    *pid,
                                    crate::engine::mach_qos::SchedulingTier::Foreground,
                                    still_current,
                                );
                                drop(mgr);
                                receipt_detail = unfreeze_warmup_note(
                                    &reason,
                                    disposition,
                                    outcome.error.as_deref(),
                                );
                            }
                        }
                        // A5/D1 fix (round-3): previously we blanket-set
                        // JetsamClass::Interactive (FOREGROUND=9), which clobbered
                        // AUDIO (18), AUDIO_AND_ACCESSORY (10), VITAL (12), etc.
                        // The correct restoration path runs from
                        // daemon_helpers::unfreeze_pids_verified(), which has
                        // access to `FrozenEntry::original_jetsam_priority`. Here
                        // we leave jetsam priority untouched when we don't know
                        // the original value.
                        frozen.remove(pid);
                        out.unfreezes_applied += 1;
                        out.throttle_reverted += 1;
                        out.newly_unfrozen_pids.push(*pid);
                    }
                }
                RootAction::SetSysctl(s) => {
                    let key = s.key();
                    let value = s.value();
                    let requested = match value.parse::<i64>() {
                        Ok(value) => value,
                        Err(_) => {
                            out.invalid_sysctl_denied += 1;
                            out.push_skip(format!("sysctl-nonnumeric:{key}={value}"));
                            block_reason = Some(BlockReason::InvalidSysctl);
                            return Ok(());
                        }
                    };
                    if !allowlist.contains(key) {
                        out.invalid_sysctl_denied += 1;
                        out.push_skip(format!("sysctl-not-allowlisted:{key}"));
                        block_reason = Some(BlockReason::InvalidSysctl);
                        return Ok(());
                    }
                    if !caps.can_sysctl {
                        out.push_skip(format!("sysctl-capability-unavailable:{key}"));
                        block_reason = Some(BlockReason::SysctlFailed);
                        return Ok(());
                    }
                    // Defense-in-depth range check. The
                    // `SetSysctlAction::new_clamped` factory already clamps
                    // numeric values, but we re-validate here to catch:
                    //   1. Type-system escape via deserialization from a
                    //      hostile journal/socket payload (Sprint 4 Phase 4
                    //      seal protects construction in-process only).
                    //   2. Kernel-rejected ranges the safety allowlist
                    //      doesn't model fully.
                    let ranges = allowlisted_sysctls_with_ranges();
                    if let Some(range) = ranges.iter().find(|r| r.key == key) {
                        if let Ok(numeric_val) = value.parse::<i64>() {
                            if numeric_val < range.min || numeric_val > range.max {
                                out.invalid_sysctl_denied += 1;
                                out.push_skip(format!("sysctl-out-of-range:{key}={value}"));
                                block_reason = Some(BlockReason::SysctlOutOfRange);
                                return Ok(());
                            }
                        }
                    }
                    // Read current value — doubles as existence check.
                    // Uses timeout wrapper: sysctlbyname can block as root.
                    let observed_before = match sysctl_read_numeric_with_timeout(key) {
                        Some(val) => {
                            before = Some(val.value.to_string());
                            val
                        }
                        None => {
                            // Read timed out (worker thread saturated) or key
                            // unreadable. Without push_skip, journal records
                            // success=true with before=null/after=null —
                            // 146 phantom entries observed in 7h prod soak
                            // (fix 2026-05-07).
                            out.invalid_sysctl_denied += 1;
                            out.push_skip(format!("sysctl-read-failed:{key}"));
                            block_reason = Some(BlockReason::InvalidSysctl);
                            return Ok(());
                        }
                    };
                    // Skip no-op writes: if current value already equals the
                    // proposed value, don't issue the write nor emit a journal
                    // entry. After the Phase C clamp landed, governor began
                    // emitting clamped-to-current writes (e.g. delayed_ack=3
                    // when sysctl already reads 3), inflating the journal
                    // with success-but-unchanged entries (fix 2026-05-07).
                    if observed_before.value == requested {
                        out.push_skip(format!("sysctl-noop:{key}={value}"));
                        return Ok(());
                    }
                    if !dry_run {
                        let transaction = sysctl_numeric_transaction_with_timeout(
                            key,
                            observed_before,
                            requested,
                        );
                        let observed = match transaction {
                            Some(NumericSysctlTransaction::Applied(observed)) => observed,
                            Some(NumericSysctlTransaction::NoOp) => {
                                out.push_skip(format!("sysctl-noop:{key}={value}"));
                                return Ok(());
                            }
                            Some(NumericSysctlTransaction::ReadFailed) => {
                                out.push_skip(format!("sysctl-transaction-read-failed:{key}"));
                                block_reason = Some(BlockReason::SysctlFailed);
                                return Ok(());
                            }
                            Some(NumericSysctlTransaction::PreconditionChanged) => {
                                out.push_skip(format!(
                                    "sysctl-precondition-changed:{} expected={}",
                                    key, observed_before.value
                                ));
                                block_reason = Some(BlockReason::SysctlFailed);
                                return Ok(());
                            }
                            Some(NumericSysctlTransaction::RecoverySettled) => {
                                out.push_skip(format!("sysctl-recovery-settled:{key}"));
                                return Ok(());
                            }
                            Some(NumericSysctlTransaction::WalBlocked) => {
                                anyhow::bail!("sysctl durable WAL unavailable: {key}");
                            }
                            Some(NumericSysctlTransaction::RecoveryPending) => {
                                anyhow::bail!("sysctl recovery pending: {key}");
                            }
                            Some(NumericSysctlTransaction::WriteFailed(errno)) => {
                                anyhow::bail!("sysctl write failed: {key}={value}: errno={errno}");
                            }
                            Some(NumericSysctlTransaction::Uncertain(observed)) => {
                                crate::engine::lse_counters::LSE_COUNTERS
                                    .inc_mediator_postcondition_violation();
                                let outcome = NumericSysctlTransaction::Uncertain(observed);
                                // Lost confirmation is not a mutation. The
                                // receipt stays Failed so learning cannot
                                // treat the uncertain value as applied.
                                action_applied = numeric_sysctl_transaction_confirmed(&outcome);
                                if let NumericSysctlTransaction::Uncertain(observed) = outcome {
                                    after = observed.map(|value| value.value.to_string());
                                }
                                anyhow::bail!(
                                    "sysctl reconciliation: state uncertain after failed compensation: {}={} observed={}",
                                    key,
                                    requested,
                                    after.as_deref().unwrap_or("unreadable")
                                );
                            }
                            None => {
                                anyhow::bail!(
                                    "sysctl transaction timed out; worker owns compensation: {key}={value}"
                                );
                            }
                        };
                        after = Some(observed.value.to_string());
                        action_applied = true;
                        out.sysctl_applied += 1;
                        // S10 producer: enroll post-Receipt observation. The
                        // consumer re-reads the native i32/i64 width after the
                        // 5 s settle window and bumps effect_decay_detected_total on
                        // mismatch (kernel reverted, sysctl saturated to a
                        // different value, etc).
                        if let Some(post_str) = after.as_ref() {
                            if let Ok(post_val) = post_str.parse::<i64>() {
                                crate::engine::effect_decay::record_global(
                                    crate::engine::effect_decay::PendingObservation {
                                        effect_id: 0,
                                        pid: 0,
                birth: None,
                                        kind:
                                            crate::engine::effect_decay::ObsKind::Sysctl,
                                        key: Some(key.to_string()),
                                        value_post: post_val,
                                        deadline: std::time::Instant::now()
                                            + crate::engine::effect_decay::DecayWatchdog::settle_window(),
                                        // Build-shim (see jetsam site above). SetSysctl has
                                        // no per-process name in scope; defaulting to false
                                        // is correct — sysctl keys are global, not per-PID.
                                        hard_protected: false,
                                    },
                                );
                            }
                        }
                    }
                }
                RootAction::SetMemorystatus {
                    pid,
                    start_sec,
                    start_usec,
                    ..
                } => {
                    if *start_sec == 0
                        || !ProcessIdentity::verify(*pid, None, *start_sec, *start_usec)
                    {
                        out.push_skip(format!("stale-memorystatus-identity:pid={pid}"));
                        block_reason = Some(BlockReason::PidRecycled);
                        return Ok(());
                    }
                    // Coalition guard: never pressure a PID whose coalition
                    // is in the active fg envelope. memorystatus_vm_pressure_send
                    // forces the target to drop caches; doing this to a
                    // helper of the user's active app produces stutter.
                    if coalition_guard
                        .map(|g| g.is_protected(*pid))
                        .unwrap_or(false)
                    {
                        out.push_skip(format!("active-coalition:pid={}", *pid));
                        block_reason = Some(BlockReason::ActiveCoalition);
                        return Ok(());
                    }
                    // 2026-08-23: this used to demand `can_memory_pressure_send`
                    // and give up. That sysctl is gone on macOS 26, so the
                    // whole action was refused on every cycle at every
                    // pressure while the daemon still held two working
                    // mechanisms. Ask the lever what this host actually
                    // offers, restricted to mechanisms that need no later
                    // revert — the executor owns no lifecycle for this action.
                    let mechanism =
                        crate::engine::memory_relief::select_self_contained_relief(caps);
                    let Some(mechanism) = mechanism else {
                        out.push_skip(format!("no-relief-mechanism:pid={}", *pid));
                        block_reason = Some(BlockReason::MemorystatusFailed);
                        return Ok(());
                    };
                    if !dry_run {
                        // Guard: never send memory pressure to protected/critical processes.
                        let is_protected = crate::engine::process_identity::proc_name_for_pid(*pid)
                            .map(|name| {
                                let nl = name.to_ascii_lowercase();
                                protected
                                    .iter()
                                    .any(|p| nl.contains(&p.to_ascii_lowercase()))
                                    || critical_bg
                                        .iter()
                                        .any(|c| nl.contains(&c.to_ascii_lowercase()))
                                    // 2026-06-21 (P2, playback-easing Wave 1):
                                    // complete-mediation chokepoint — never send
                                    // memorystatus pressure to a Chromium/Brave
                                    // helper. A live 4K renderer dropping caches
                                    // mid-decode = frame drop. Last line of
                                    // defense; do not trust the upstream nominate
                                    // guard (03472d7/a98b33a rule).
                                    || crate::engine::safety::is_chromium_family(&name)
                            })
                            .unwrap_or(false);
                        if !is_protected {
                            // Capture the result so a failed write doesn't
                            // get silently logged as success in the journal.
                            // Observed 2026-04-30: sysctl writes failed under
                            // OOM crisis but `paging_hints_applied` still
                            // incremented, masking the broken signal path.
                            // The same rule holds for every mechanism: applied
                            // only on a confirmed effect.
                            use crate::engine::memory_relief::ReliefMechanism;
                            let ok = match mechanism {
                                ReliefMechanism::PressureSendSysctl => {
                                    // Global pressure-send is not a per-PID
                                    // actuator despite accepting a PID value.
                                    // Only ContinuityGuardian's typed purge
                                    // path may invoke it.
                                    false
                                }
                                ReliefMechanism::PurgeableRegions => {
                                    // Reclaims only regions the process itself
                                    // marked volatile, and reports how many.
                                    // Zero purged is a no-op, not a success.
                                    crate::engine::compressor_aware::purge_purgeable_regions(*pid)
                                        .is_some_and(|purged| purged > 0)
                                }
                                // Unreachable: `select_self_contained_relief`
                                // never returns a mechanism that persists.
                                // Refuse rather than apply one anyway.
                                ReliefMechanism::WarnLimit => false,
                            };
                            if ok {
                                action_applied = true;
                                out.paging_hints_applied += 1;
                            } else {
                                out.push_skip(format!(
                                    "memorystatus-relief-failed:pid={}:via={}",
                                    *pid,
                                    mechanism.as_str()
                                ));
                                anyhow::bail!(
                                    "memorystatus relief via {} failed for pid={pid}",
                                    mechanism.as_str()
                                );
                            }
                        }
                    }
                }
                RootAction::ToggleSpotlight { .. } => {
                    if !dry_run && caps.can_mdutil {
                        return Err(anyhow::anyhow!(
                            "Spotlight requires owned durable worker permit"
                        ));
                    }
                }
                RootAction::QuarantineDaemon { daemon, active, .. } => {
                    if *active
                        && crate::engine::safety::freeze_is_permitted(
                            daemon,
                            &policy_all,
                            policy_all_ac.as_deref(),
                        )
                        .is_err()
                    {
                        out.push_skip(format!("protected:{daemon}"));
                        block_reason = Some(BlockReason::ProtectedProcess);
                        return Ok(());
                    }
                    // Keep reading the legacy action, but never signal by name.
                    // Use the identity-bound FreezeProcess/UnfreezeProcess instead.
                    out.push_skip("quarantine requires a process birth stamp".to_string());
                    block_reason = Some(BlockReason::PidRecycled);
                }
                RootAction::SetThreadQoS {
                    pid,
                    name,
                    thread_id,
                    tier,
                    affinity_tag,
                    start_sec,
                    start_usec,
                    ..
                } => {
                    if protected.iter().any(|p| name.contains(p)) {
                        return Ok(());
                    }
                    // Coalition guard: only skip when the requested QoS would
                    // demote (Background / Utility). Boosting (Interactive)
                    // toward an active-coalition helper is desirable.
                    let demotes = !matches!(tier.as_str(), "interactive");
                    if demotes
                        && coalition_guard
                            .map(|g| g.is_protected(*pid))
                            .unwrap_or(false)
                    {
                        block_reason = Some(BlockReason::ActiveCoalition);
                        return Ok(());
                    }
                    // Inv#11 (2026-06-06): real start_sec verify; previously
                    // `0,0` legacy fallback. Adds explicit
                    // BlockReason::PidRecycled (was silent skip before this
                    // sprint — see audit trace consumers in dashboards).
                    if !ProcessIdentity::verify(*pid, Some(name), *start_sec, *start_usec) {
                        crate::engine::lse_counters::LSE_COUNTERS.inc_pid_recycle_block();
                        block_reason = Some(BlockReason::PidRecycled);
                        return Ok(());
                    }
                    if *thread_id == 0 {
                        out.push_skip("thread-identity-unavailable".into());
                        return Ok(());
                    }
                    let thread_tier = match tier.as_str() {
                        "interactive" => ThreadTier::Interactive,
                        "background" => ThreadTier::Background,
                        _ => ThreadTier::Utility,
                    };
                    if !dry_run {
                        // FIX-4-v2 (2026-06-07): phantom-enrollment guard
                        // chain mirrors the Boost arm. Pre-syscall checks
                        // (caps.can_taskpolicy + qos_mgr.is_some()) are
                        // load-bearing because the Round-2 enrollment was
                        // gated only on the `ok` boolean returned by
                        // apply_raw — but on a system where the qos_mgr is
                        // None we never even entered the inner block, so
                        // no enrollment could happen and the counter would
                        // skew. Explicitly bump the skip counter when the
                        // outer caps/qos_mgr guards fail so the metric
                        // captures BOTH "no manager" and "syscall failed"
                        // pathways.
                        if caps.can_taskpolicy {
                            if let Some(arc) = qos_mgr.as_ref() {
                                // S4 cutover (2026-06-06 cont.): route through
                                // ThreadPolicyEffector::apply_raw so the typed
                                // chokepoint is the SOLE writer of thread QoS state.
                                // Counter `mediator_thread_policy_total` increments
                                // only on syscall success — see effector counter
                                // semantics doc-comment for the attempts-vs-applies
                                // distinction. Identity guard already verified
                                // above (Inv#11 early-return); apply_raw is the
                                // post-verification dispatch path.
                                let effector = crate::engine::mediator::ThreadPolicyEffector::new(
                                    std::sync::Arc::clone(arc),
                                );
                                let expected_generation = arc
                                    .lock()
                                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                                    .thread_qos_generation()
                                    .wrapping_add(1);
                                let (_legacy_ok, _syscall_us, _legacy_applied) = effector
                                    .apply_raw(
                                        *pid,
                                        *thread_id,
                                        thread_tier,
                                        *affinity_tag,
                                        (*start_sec, *start_usec),
                                    );
                                let qos_outcome = arc
                                    .lock()
                                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                                    .thread_qos_outcome_for(
                                        expected_generation,
                                        *pid,
                                        *thread_id,
                                        thread_tier,
                                    );
                                let qos_diagnostic = qos_outcome
                                    .as_ref()
                                    .map(|outcome| outcome.diagnostics.compact())
                                    .unwrap_or_else(|| "diagnostic=unavailable".to_string());
                                if qos_outcome.as_ref().is_some_and(|outcome| {
                                    outcome.diagnostics.terminal
                                        == crate::engine::mach_qos::MachQoSTerminal::UndoNotDurable
                                }) {
                                    // A real, verified thread was selected,
                                    // but there is no per-thread durable
                                    // rollback contract in EffectLedger.
                                    // No Mach policy write occurred; do not
                                    // invent Applied or use the NICE fallback
                                    // reserved for task-port denials.
                                    out.push_skip(format!(
                                        "thread-qos-direct-undo-unavailable:{qos_diagnostic}"
                                    ));
                                    block_reason = Some(BlockReason::EpistemicHigh);
                                    return Ok(());
                                }
                                if qos_outcome.as_ref().is_some_and(|o| matches!(o.diagnostics.terminal,
                                    crate::engine::mach_qos::MachQoSTerminal::ThreadIndexOutOfRange | crate::engine::mach_qos::MachQoSTerminal::ThreadListEmpty)) {
                                    out.push_skip("observed-thread-gone".into());
                                    return Ok(());
                                }
                                let qos_mutated = qos_outcome
                                    .as_ref()
                                    .is_some_and(|outcome| outcome.applied_credit_authorized());
                                if qos_mutated {
                                    action_applied = true;
                                    out.thread_qos_applied += 1;
                                    if tier == "background" {
                                        out.thread_qos_cold_routes += 1;
                                    } else {
                                        out.thread_qos_hot_routes += 1;
                                    }
                                    receipt_detail = Some(format!("thread-qos:{qos_diagnostic}"));
                                    // FIX-4-v2 (2026-06-07): enrollment
                                    // strictly post-syscall — `ok=true`
                                    // means ThreadPolicyEffector observed
                                    // a successful set_thread_qos return.
                                    // The four-part guard chain
                                    // (!dry_run + caps.can_taskpolicy +
                                    // qos_mgr.is_some() + ok) is enforced
                                    // by the surrounding `if` ladder; no
                                    // PendingObservation is recorded for
                                    // would-be no-op or failed mutations.
                                    // is_hp routes through
                                    // `safety::is_boost_forbidden` so
                                    // family-root demotions/promotions on
                                    // structurally-misclassified targets
                                    // (Brave/Chromium) feed the HP
                                    // disagreement window. value_post
                                    // encodes the post-syscall ThreadTier
                                    // discriminant
                                    // (Interactive=0/Utility=1/Background=2
                                    // by declaration order, see
                                    // mach_qos.rs:314).
                                    let is_hp = crate::engine::safety::is_boost_forbidden(name);
                                    let tier_post: i64 = match thread_tier {
                                        ThreadTier::Interactive => 0,
                                        ThreadTier::Utility => 1,
                                        ThreadTier::Background => 2,
                                    };
                                    crate::engine::effect_decay::record_global(
                                        crate::engine::effect_decay::PendingObservation {
                                            effect_id: 0,
                                            pid: *pid,
                                            birth: Some((*start_sec, *start_usec)),
                                            kind:
                                                crate::engine::effect_decay::ObsKind::MachPolicy,
                                            key: None,
                                            value_post: tier_post,
                                            deadline: std::time::Instant::now()
                                                + crate::engine::effect_decay::DecayWatchdog::settle_window(),
                                            hard_protected: is_hp,
                                        },
                                    );
                                } else if qos_outcome.as_ref().is_some_and(|outcome| {
                                    should_use_thread_qos_nice_fallback(thread_tier, outcome)
                                }) {
                                    let Some(_fallback_nice_slot_guard) = crate::engine::effect_ledger::try_begin_global_actuator_slots(
                                        &[crate::engine::effect_ledger::AppliedEffect::Nice {
                                            pid: *pid,
                                            prior: 0,
                                        }],
                                        (*start_sec, *start_usec),
                                    ) else {
                                        // The r17 NICE fallback must not
                                        // clobber a cold-replayed older PID's
                                        // rollback slot. No `setpriority` ran.
                                        out.push_skip(format!(
                                            "thread-qos-fallback-undo-slot-other-birth:pid={pid}"
                                        ));
                                        block_reason = Some(BlockReason::EpistemicHigh);
                                        return Ok(());
                                    };
                                    match set_nice_with_prewrite(
                                        *pid,
                                        THREAD_QOS_NICE_FALLBACK,
                                        (*start_sec, *start_usec),
                                        |prior| {
                                            crate::engine::effect_ledger::arm_native_undo_prewrite_global(
                                                crate::engine::effect_ledger::AppliedEffect::Nice {
                                                    pid: *pid,
                                                    prior,
                                                },
                                                (*start_sec, *start_usec),
                                                "thread-qos fallback: nice -2",
                                            )
                                            .map_err(anyhow::Error::from)
                                        },
                                    ) {
                                        Ok(Some(prior)) => {
                                            let readback = native_nice_matches_for_birth(
                                                *pid,
                                                (*start_sec, *start_usec),
                                                THREAD_QOS_NICE_FALLBACK,
                                            );
                                            let credit = crate::engine::effect_ledger::commit_verified_native_effect(
                                                true,
                                                readback,
                                                || {
                                                    let effect = crate::engine::effect_ledger::AppliedEffect::Nice {
                                                        pid: *pid,
                                                        prior,
                                                    };
                                                    crate::engine::effect_ledger::record_global(
                                                        effect,
                                                        THREAD_QOS_FALLBACK_TTL,
                                                        (*start_sec, *start_usec),
                                                        "thread-qos fallback: nice -2",
                                                    );
                                                    crate::engine::effect_ledger::is_global_owner_for_birth(
                                                        &effect,
                                                        "thread-qos fallback: nice -2",
                                                        (*start_sec, *start_usec),
                                                    )
                                                },
                                            );
                                            if credit {
                                                action_applied = true;
                                                receipt_detail = Some(format!(
                                                    "thread-qos:{qos_diagnostic},fallback=nice--2,native-ack"
                                                ));
                                            } else {
                                                // A possible native mutation
                                                // stays in EffectLedger even
                                                // though attribution is vetoed.
                                                out.push_skip(format!(
                                                    "thread-qos-fallback-readback-unverified:pid={pid}"
                                                ));
                                                block_reason = Some(BlockReason::EpistemicHigh);
                                            }
                                        }
                                        Ok(None) => {
                                            let refreshed =
                                                crate::engine::effect_ledger::refresh_nice_global(
                                                    *pid,
                                                    THREAD_QOS_FALLBACK_TTL,
                                                    (*start_sec, *start_usec),
                                                );
                                            receipt_detail = Some(format!(
                                                "thread-qos:{qos_diagnostic},fallback=nice--2,no-op,owned={refreshed}"
                                            ));
                                        }
                                        Err(error) => {
                                            anyhow::bail!(
                                                "thread QoS failed ({qos_diagnostic}); nice -2 fallback failed: {error}"
                                            );
                                        }
                                    }
                                } else {
                                    // No thread policy mutation was confirmed. Bump
                                    // the phantom-skip counter so the
                                    // delta between "would have enrolled
                                    // pre-fix" and "did not enroll
                                    // post-fix" is visible in
                                    // runtime_metrics.json.
                                    crate::engine::lse_counters::LSE_COUNTERS
                                        .inc_effect_decay_phantom_enroll_skipped();
                                    anyhow::bail!(
                                        "thread QoS failed for pid={pid},thread={thread_id}: {qos_diagnostic}"
                                    );
                                }
                                // affinity_tag fallback handled inside
                                // ThreadPolicyEffector::apply_raw — caller no
                                // longer needs to drive it separately.
                            } else {
                                // qos_mgr unwired — surface the missed
                                // enrollment opportunity.
                                crate::engine::lse_counters::LSE_COUNTERS
                                    .inc_effect_decay_phantom_enroll_skipped();
                                block_reason = Some(BlockReason::CapabilityUnavailable);
                                out.push_skip(format!(
                                    "unsupported-actuator:thread-qos-manager-unavailable:{name}"
                                ));
                            }
                        } else {
                            // task_policy unavailable on this build/host
                            // — same skip semantics as the qos_mgr=None
                            // branch.
                            crate::engine::lse_counters::LSE_COUNTERS
                                .inc_effect_decay_phantom_enroll_skipped();
                            block_reason = Some(BlockReason::CapabilityUnavailable);
                            out.push_skip(format!(
                                "unsupported-actuator:task-policy-unavailable:{name}"
                            ));
                        }
                    }
                }
            }
            Ok(())
        })();

        // Journal success preserves dry-run simulation semantics. The audit
        // trace below deliberately uses `action_applied` instead: learning and
        // cross-cycle suppression require a confirmed system mutation.
        let success = result.is_ok() && out.last_skip.is_none() && (dry_run || action_applied);

        let decision_outcome = root_action_outcome(
            action_applied,
            &result,
            block_reason,
            out.last_skip.as_deref(),
        );
        let decision_detail = result
            .as_ref()
            .err()
            .map(ToString::to_string)
            .or_else(|| out.last_skip.clone())
            .or_else(|| block_reason.map(|reason| format!("{reason:?}")))
            .or(receipt_detail)
            .unwrap_or_else(|| reason.clone());
        out.decision_events.push(decision_event_for_root_action(
            &action,
            decision_outcome,
            decision_detail,
        ));

        out.audit_traces.push(PolicyDecisionTrace {
            t: Utc::now(),
            cycle: 0, // Filled by caller
            intended_action: action.clone(),
            decision_reason,
            applied: action_applied,
            block_reason,
            pressure: memory_pressure as f32,
            swap_gb: (crate::engine::host_vm_info::get_swap_used_bytes() as f32
                / (1024.0 * 1024.0 * 1024.0)),
            thrashing: thrashing_score as f32,
        });

        if let Err(e) = result {
            out.failures += 1;
            out.last_error = Some(e.to_string());
        }

        let journal_reason = match out.last_skip.take() {
            Some(s) => format!("skip:{s}"),
            None => reason,
        };

        // 2026-05-14: suppress sysctl-noop entries from journal flood.
        // network_optimizer (main.rs:3726) emits 4 sysctls every 30 cycles
        // without consulting the live kernel value; execute detects noop
        // and would otherwise write a `skip:sysctl-noop:KEY=VAL` line on
        // every cycle. These entries are non-actionable telemetry noise
        // — the journal is for OUTCOMES, not for "we tried but the kernel
        // already had the right value". Drop them at the journal boundary.
        if journal_reason.starts_with("skip:sysctl-noop:") {
            continue;
        }
        // A non-mutating boost is expected for an already-foreground or
        // SIP-protected process. Keep it in PolicyDecisionTrace for runtime
        // observability, but avoid persistent journal I/O for a retryable no-op.
        if journal_reason.starts_with("skip:boost-no-mutation:") {
            continue;
        }
        if journal_reason.starts_with("skip:boost-already-satisfied:") {
            continue;
        }
        if journal_reason.starts_with("skip:boost-protected:apollo-optimizer") {
            continue;
        }

        // Phase 5.3 wiring (2026-05-16): cycle-wide journal chokepoint.
        // Build a structured `Rationale` from the action's own
        // (action_class, decision_reason, reason) tuple. Attach only when
        // the action actually executed — skipped actions already carry
        // their skip reason in `journal_reason` and a structured rationale
        // would be misleading ("we threw a Throttle action with the
        // following Rationale" when the system never threw it).
        //
        // NotebookLM 2026-05-16 monitor target:
        //   `journal_rationales_attached_total / actions_pushed_total >= 0.90`
        // over 1000 cycles. Lower than 0.90 means a non-skip path is
        // bypassing this site — investigate.
        let rationale = if success && !journal_reason.starts_with("skip:") {
            let r = crate::engine::audit_types::Rationale::new(
                action.action_class(),
                format!("{:?}", action.decision_reason()),
                action.reason().to_string(),
            );
            crate::engine::lse_counters::LSE_COUNTERS.inc_journal_rationale_attached();
            Some(r)
        } else {
            None
        };

        pending_journal.push(JournalEntry {
            timestamp: Utc::now(),
            action,
            before,
            after,
            success,
            reason: journal_reason,
            rationale,
        });
    }

    // Flush the entire cycle's journal in a single batched append. Failures
    // here are logged via eprintln! (diagnostic-only) and never affect the
    // outcomes counters — the kernel already owns the authoritative state.
    if !pending_journal.is_empty() {
        match append_journal_batch(journal_path, &pending_journal) {
            Ok(journal_outcome) => {
                out.journal_rotations += journal_outcome.rotated as u64;
                out.journal_rotation_failures += journal_outcome.rotation_failed as u64;
            }
            Err(e) => eprintln!("[execute_actions] batched journal append failed: {e}"),
        }
    }

    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn legacy_public_executor_cannot_mutate_from_root_without_saga_authority() {
        use super::*;
        let mut caps = make_caps();
        caps.is_root = true;
        caps.can_mdutil = true;
        let action = RootAction::ToggleSpotlight {
            enabled: false,
            reason: "adversarial direct-call bypass".into(),
            decision_reason: crate::engine::audit_types::DecisionReason::PressureContext,
        };
        let dir = tempfile::tempdir().unwrap();
        let journal = dir.path().join("unauthorized-live.jsonl");
        let mut frozen = HashSet::new();
        let outcomes = execute_actions(
            vec![action],
            &caps,
            &journal,
            &mut frozen,
            &[],
            &[],
            None,
            None,
            false,
            0.0,
            0.0,
            None,
            0.0,
        );
        assert_eq!(
            outcomes.failures, 0,
            "authorization rejection is not a syscall failure"
        );
        assert_eq!(
            outcomes.decision_events.as_slice()[0].outcome,
            ActuatorDecisionOutcome::Blocked
        );
        assert!(outcomes.decision_events.as_slice()[0]
            .detail
            .contains("durable-saga-required"));
        assert!(matches!(
            outcomes.audit_traces.as_slice(),
            [PolicyDecisionTrace {
                applied: false,
                block_reason: Some(BlockReason::EpistemicHigh),
                ..
            }]
        ));
        assert!(
            !journal.exists(),
            "rejected direct call must not reach executor/journal"
        );
        assert!(frozen.is_empty());
    }

    #[test]
    fn root_legacy_executor_keeps_dry_run_simulation_available() {
        use super::*;
        let mut caps = make_caps();
        caps.is_root = true;
        let dir = tempfile::tempdir().unwrap();
        let journal = dir.path().join("dry-run.jsonl");
        let mut frozen = HashSet::new();
        let outcomes = execute_actions(
            vec![RootAction::UnfreezeProcess {
                pid: GHOST_PID,
                name: "dry-run-ghost".into(),
                reason: "simulation".into(),
                decision_reason: crate::engine::audit_types::DecisionReason::PressureContext,
                start_sec: 0,
                start_usec: 0,
            }],
            &caps,
            &journal,
            &mut frozen,
            &[],
            &[],
            None,
            None,
            true,
            0.0,
            0.0,
            None,
            0.0,
        );
        assert_eq!(outcomes.failures, 0);
        assert!(outcomes.audit_traces.iter().all(|trace| !trace.applied));
    }

    #[test]
    fn permitted_executor_rejects_mismatch_before_effect() {
        use super::*;
        use crate::engine::causal_saga_consumption::EffectPermit;
        let action = |enabled| RootAction::ToggleSpotlight {
            enabled,
            reason: "test".into(),
            decision_reason: crate::engine::audit_types::DecisionReason::PressureContext,
        };
        let permit = EffectPermit::test_for_action(&action(true));
        let dir = tempfile::tempdir().unwrap();
        let journal = dir.path().join("effects");
        let mut frozen = HashSet::new();
        let result = execute_permitted_action(
            permit,
            action(false),
            &make_caps(),
            &journal,
            &mut frozen,
            &[],
            &[],
            None,
            None,
            true,
            0.0,
            0.0,
            None,
            0.0,
        );
        assert!(matches!(
            result,
            Err(crate::engine::causal_saga::SagaError::InvalidEvidence)
        ));
        assert!(!journal.exists());
        assert!(frozen.is_empty());
    }

    #[test]
    fn permit_without_guardian_cannot_reach_legacy_executor_even_for_matching_action() {
        use super::*;
        use crate::engine::causal_saga_consumption::EffectPermit;
        let action = RootAction::ToggleSpotlight {
            enabled: true,
            reason: "valid Saga permit but no Guardian".into(),
            decision_reason: crate::engine::audit_types::DecisionReason::PressureContext,
        };
        let permit = EffectPermit::test_for_action(&action);
        let dir = tempfile::tempdir().unwrap();
        let journal = dir.path().join("permit-without-guardian.jsonl");
        let mut frozen = HashSet::new();
        let result = execute_permitted_action(
            permit,
            action,
            &make_caps(),
            &journal,
            &mut frozen,
            &[],
            &[],
            None,
            None,
            false,
            0.0,
            0.0,
            None,
            0.0,
        );
        assert!(matches!(
            result,
            Err(crate::engine::causal_saga::SagaError::InvalidEvidence)
        ));
        assert!(!journal.exists());
        assert!(frozen.is_empty());
    }
    #[test]
    fn invalid_samples_do_not_bypass_assertion_protection() {
        use super::measured_freeze_crisis;
        for value in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -1.0] {
            assert!(!measured_freeze_crisis(value, 0.0));
            assert!(!measured_freeze_crisis(0.2, value));
        }
        assert!(!measured_freeze_crisis(1.1, 0.0));
        assert!(!measured_freeze_crisis(0.69, 9_999.0));
        assert!(measured_freeze_crisis(0.70, 0.0));
        assert!(measured_freeze_crisis(0.2, 10_000.0));
    }

    #[test]
    fn pass21_boost_caller_prewrite_vetoes_recycled_birth_without_erasing_undo() {
        use super::boost_reversible_slots_admit_birth;
        use crate::engine::effect_ledger::{AppliedEffect, EffectLedger};
        use std::time::Duration;

        let pid = 8_091_921;
        let old_birth = (42_000, 91);
        let new_birth = (42_001, 91);
        for effect in [
            AppliedEffect::Nice { pid, prior: 11 },
            AppliedEffect::MachTier { pid },
            AppliedEffect::TaskQoS { pid },
        ] {
            let mut ledger = EffectLedger::new();
            ledger.record(
                effect,
                Duration::from_secs(40),
                old_birth,
                "boost: Foreground tier",
            );
            let (recovered, stats) = EffectLedger::restore(ledger.persisted());
            assert_eq!(stats.restored, 1);
            assert!(
                !boost_reversible_slots_admit_birth(pid, new_birth, true, |slots, birth| {
                    recovered.actuator_slots_admit_birth(slots, birth)
                }),
                "any individual old undo slot must veto all three Boost native writes"
            );
            assert!(
                boost_reversible_slots_admit_birth(pid, old_birth, true, |slots, birth| {
                    recovered.actuator_slots_admit_birth(slots, birth)
                }),
                "original PID+nacimiento must preserve normal legitimate renewal"
            );
            assert!(
                recovered.has_recorded_effect_slot(&effect),
                "prewrite abstention never deletes a physical undo"
            );
            assert_eq!(
                recovered.len(),
                1,
                "cold replay still retains exactly one physical owner"
            );
        }
    }

    #[test]
    fn pass21_boost_nice_only_does_not_block_on_unwritable_mach_kind() {
        use super::boost_reversible_slots_admit_birth;
        use crate::engine::effect_ledger::{AppliedEffect, EffectLedger};
        use std::time::Duration;
        let pid = 8_091_922;
        let prior_birth = (41_001, 8);
        let new_birth = (41_002, 8);
        let mut ledger = EffectLedger::new();
        ledger.record(
            AppliedEffect::MachTier { pid },
            Duration::from_secs(30),
            prior_birth,
            "boost: Foreground tier",
        );
        let (recovered, stats) = EffectLedger::restore(ledger.persisted());
        assert_eq!(stats.restored, 1);
        assert!(
            boost_reversible_slots_admit_birth(pid, new_birth, false, |slots, birth| {
                recovered.actuator_slots_admit_birth(slots, birth)
            }),
            "without taskpolicy/manager only NICE can be mutated; an old Mach slot is unrelated"
        );
        assert!(
            !boost_reversible_slots_admit_birth(pid, new_birth, true, |slots, birth| {
                recovered.actuator_slots_admit_birth(slots, birth)
            }),
            "with Mach capability, old Mach undo vetoes all Boost writes"
        );
        assert!(recovered.has_recorded_effect_slot(&AppliedEffect::MachTier { pid }));
    }

    #[test]
    fn r18_direct_thread_qos_syscall_receipt_without_native_ack_and_undo_cannot_get_applied_credit()
    {
        use crate::engine::mach_qos::{MachQoSDiagnostics, MachQoSTerminal, ThreadQoSOutcome};
        let mut receipt = ThreadQoSOutcome::from_diagnostics(MachQoSDiagnostics {
            task_for_pid: Some(0),
            thread_enumeration: Some(0),
            thread_latency_policy_set: Some(0),
            thread_throughput_policy_set: Some(0),
            terminal: MachQoSTerminal::PolicySetCompleted,
        });
        assert!(
            receipt.mutated,
            "two accepted syscalls remain real mutations"
        );
        assert!(
            !receipt.applied_credit_authorized(),
            "accepted syscalls alone are not physical ACK/undo"
        );
        receipt.native_readback_verified = true;
        assert!(
            !receipt.applied_credit_authorized(),
            "ACK without durable undo cannot earn credit"
        );
        receipt.durable_undo_present = true;
        assert!(
            receipt.applied_credit_authorized(),
            "exact physical ACK and durable per-thread undo preserve a legitimate future case"
        );
        receipt.native_readback_verified = false;
        assert!(
            !receipt.applied_credit_authorized(),
            "durable undo alone is not independent XNU acknowledgement"
        );
    }

    #[test]
    fn r18_one_of_two_thread_policies_is_not_a_fully_acknowledged_treatment() {
        use crate::engine::mach_qos::{MachQoSDiagnostics, MachQoSTerminal, ThreadQoSOutcome};
        let mut receipt = ThreadQoSOutcome::from_diagnostics(MachQoSDiagnostics {
            task_for_pid: Some(0),
            thread_enumeration: Some(0),
            thread_latency_policy_set: Some(0),
            thread_throughput_policy_set: Some(5),
            terminal: MachQoSTerminal::PolicySetCompleted,
        });
        assert!(receipt.mutated && receipt.partial);
        receipt.native_readback_verified = true;
        receipt.durable_undo_present = true;
        assert!(
            !receipt.applied_credit_authorized(),
            "partial 1/2 success is not complete treatment even if a cached overall ACK is present"
        );
    }
    #[test]
    fn accepted_native_policy_write_without_exact_readback_cannot_earn_applied_credit() {
        use super::native_receipt_authorizes_credit;
        assert!(
            !native_receipt_authorizes_credit(true, None),
            "unknown physical readback cannot become Applied"
        );
        assert!(
            !native_receipt_authorizes_credit(true, Some(false)),
            "independent XNU disagreement cannot become Applied"
        );
        assert!(
            native_receipt_authorizes_credit(true, Some(true)),
            "same-birth native acknowledgement preserves legitimate credit"
        );
        assert!(
            !native_receipt_authorizes_credit(false, Some(true)),
            "readback without our syscall cannot create an applied action"
        );
    }

    #[test]
    fn physical_nice_readback_requires_original_birth_and_actual_kernel_value() {
        use super::native_nice_matches_for_birth;
        let pid = std::process::id();
        let birth = crate::engine::daemon_helpers::pid_start_time(pid);
        assert!(birth.0 > 0, "actual local process has a verifiable birth");
        let actual = unsafe {
            *libc::__error() = 0;
            let value = libc::getpriority(libc::PRIO_PROCESS, pid);
            assert!(value != -1 || *libc::__error() == 0);
            value
        };
        assert_eq!(
            native_nice_matches_for_birth(pid, birth, actual),
            Some(true)
        );
        assert_eq!(
            native_nice_matches_for_birth(pid, birth, actual + 1),
            Some(false)
        );
        assert_eq!(
            native_nice_matches_for_birth(pid, (birth.0.saturating_add(1), birth.1), actual),
            None,
            "recycled PID must never inherit a prior incarnation's physical acknowledgement"
        );
    }

    #[test]
    fn unknown_native_ack_does_not_remove_durable_nice_undo_across_checkpoint() {
        use super::native_receipt_authorizes_credit;
        use crate::engine::effect_ledger::{AppliedEffect, EffectLedger};
        let effect = AppliedEffect::Nice {
            pid: 9_999_999,
            prior: 0,
        };
        let mut ledger = EffectLedger::new();
        ledger.record(
            effect,
            std::time::Duration::from_secs(12),
            (12_345, 17),
            "boost: renice -10",
        );
        assert!(!native_receipt_authorizes_credit(true, None));
        assert!(ledger.has_recorded_effect_slot(&effect));
        let checkpoint = ledger.persisted();
        let (restored, stats) = EffectLedger::restore(checkpoint);
        assert_eq!(stats.restored, 1);
        assert!(
            restored.has_recorded_effect_slot(&effect),
            "credit abstention must not erase same-boot physical undo after cold replay"
        );
    }
    #[test]
    fn kernel_worker_clock_jumps_and_old_generations_fail_closed() {
        let mut deadline = super::SysctlRequestDeadline::new();
        deadline.wall_started = std::time::SystemTime::now() - std::time::Duration::from_secs(2);
        assert!(!deadline.is_live());
        deadline.wall_started = std::time::SystemTime::now() + std::time::Duration::from_secs(2);
        assert!(!deadline.is_live());
        deadline.wall_started = std::time::SystemTime::now();
        deadline.generation = deadline.generation.wrapping_add(1);
        assert!(!deadline.is_live());
    }

    #[test]
    fn kernel_worker_expiry_after_write_compensates_before_reporting() {
        use std::cell::Cell;
        let width = super::sysctl_direct::NumericSysctlWidth::I32;
        let before = super::sysctl_direct::NumericSysctlValue { value: 100, width };
        let owned = super::sysctl_direct::NumericSysctlValue { value: 200, width };
        let live = Cell::new(200);
        let outcome = super::reconcile_expired_numeric_outcome_with(
            super::NumericSysctlTransaction::Applied(owned),
            before,
            false,
            || {
                Some(super::sysctl_direct::NumericSysctlValue {
                    value: live.get(),
                    width,
                })
            },
            |value, _| {
                live.set(value);
                true
            },
        );
        assert_eq!(live.get(), 100);
        assert_eq!(
            outcome,
            super::NumericSysctlTransaction::WriteFailed(libc::ETIMEDOUT)
        );
    }
    #[test]
    fn kernel_worker_queue_is_bounded_and_admission_never_waits() {
        let (tx, rx) = super::sysctl_channel();
        let request = || {
            let (reply, _) = std::sync::mpsc::channel();
            super::SysctlRequest::ReadNumeric {
                key: "kern.maxvnodes".into(),
                deadline: super::SysctlRequestDeadline::new(),
                reply,
            }
        };
        assert!(tx.try_send(request()).is_ok());
        assert!(matches!(
            tx.try_send(request()),
            Err(std::sync::mpsc::TrySendError::Full(_))
        ));
        let _ = rx.try_recv().unwrap();
        assert!(tx.try_send(request()).is_ok());
    }

    #[test]
    fn kernel_worker_expired_request_performs_no_read_or_write() {
        let before = super::sysctl_direct::NumericSysctlValue {
            value: 100,
            width: super::sysctl_direct::NumericSysctlWidth::I32,
        };
        assert_eq!(
            super::run_numeric_sysctl_transaction_while_live(
                before,
                200,
                || false,
                || panic!("expired request must not poll the kernel"),
                |_, _| panic!("expired request must not mutate the kernel")
            ),
            super::NumericSysctlTransaction::WriteFailed(libc::ETIMEDOUT)
        );
    }

    #[test]
    fn kernel_worker_rejects_expired_writes_even_after_a_valid_precondition_read() {
        use std::cell::Cell;
        let before = super::sysctl_direct::NumericSysctlValue {
            value: 100,
            width: super::sysctl_direct::NumericSysctlWidth::I32,
        };
        let live = Cell::new(true);
        let writes = Cell::new(0);
        let result = super::run_numeric_sysctl_transaction_while_live(
            before,
            200,
            || live.get(),
            || {
                live.set(false);
                Some(before)
            },
            |_, _| {
                writes.set(writes.get() + 1);
                Ok(())
            },
        );
        assert_eq!(
            result,
            super::NumericSysctlTransaction::WriteFailed(libc::ETIMEDOUT)
        );
        assert_eq!(writes.get(), 0);
    }
    use super::*;
    use crate::engine::audit_types::DecisionReason;
    use std::cell::Cell;
    use std::collections::HashSet;

    #[test]
    fn unfreeze_warmup_failure_stays_on_the_applied_receipt() {
        use crate::engine::mach_qos::QoSAuditDisposition;
        assert_eq!(
            unfreeze_warmup_note("resume", QoSAuditDisposition::Applied, None),
            None
        );
        assert_eq!(
            unfreeze_warmup_note("resume", QoSAuditDisposition::NoOp, None),
            None
        );
        let failed = unfreeze_warmup_note(
            "resume",
            QoSAuditDisposition::Failed,
            Some("task_for_pid failed: kern_return=5"),
        )
        .expect("a failed warmup names the syscall");
        assert!(failed.contains("resume"));
        assert!(failed.contains("failed"));
        assert!(failed.contains("kern_return=5"));
        let blocked = unfreeze_warmup_note("resume", QoSAuditDisposition::Blocked, None)
            .expect("a blocked warmup names the protection");
        assert!(blocked.contains("protected process"));
    }

    #[test]
    fn identity_lost_before_dispatch_keeps_the_candidate() {
        use crate::engine::cognitive_contract::{
            admission_id_for, BoundedSupportSet, CognitiveDecisionContext, CognitiveIdentity,
            CognitiveProcessTarget, ExpectedOutcome, IntentRationale, OutcomeDirection,
            ProcessIntent, UnifiedIntent,
        };
        use crate::engine::cognitive_model::{
            classify_post_admission_stop, PostAdmissionStop, IDENTITY_LOST_BEFORE_DISPATCH,
        };
        use crate::engine::rsi::GenerationId;
        use crate::engine::world_state::WorldIdentity;

        let boost = RootAction::BoostProcess {
            pid: 42,
            name: "Editor".to_string(),
            reason: "interactive".to_string(),
            decision_reason: DecisionReason::InteractiveFocus,
            start_sec: 8,
            start_usec: 1,
        };
        let identity = CognitiveIdentity::try_new(
            WorldIdentity {
                daemon_epoch: 1,
                revision: 1,
                capability_revision: 1,
                ..WorldIdentity::default()
            },
            GenerationId(1),
        )
        .unwrap();
        let intent = UnifiedIntent::ProcessBoost(ProcessIntent {
            target: CognitiveProcessTarget::try_new(42, "Editor".into(), 8, 1).unwrap(),
            rationale: IntentRationale {
                reason: "interactive".into(),
                decision_reason: DecisionReason::InteractiveFocus,
            },
        });
        let mut context = CognitiveDecisionContext::try_new(
            identity,
            intent,
            BoundedSupportSet::new(),
            ExpectedOutcome {
                objective: crate::engine::telemetry_medallion::ActuatorObjective::Responsiveness,
                direction: OutcomeDirection::Improve,
                horizon_cycles: 2,
            },
        )
        .unwrap();
        context.stamp_materialization(91, "materialized");
        let materialization_id = context.materialization_id().unwrap();
        context.stamp_admission(admission_id_for(materialization_id, "admitted"), "admitted");

        let named = identity_lost_before_dispatch_event(&boost, Some(context.clone()));
        assert_eq!(named.outcome, ActuatorDecisionOutcome::Blocked);
        assert_eq!(named.detail, IDENTITY_LOST_BEFORE_DISPATCH);
        assert_eq!(
            named.attribution,
            crate::engine::decision_ledger::ReceiptAttribution::local("pre-dispatch-safety")
        );
        assert_eq!(
            classify_post_admission_stop(&named.detail),
            Some(PostAdmissionStop::IdentityLost)
        );
        let attached = named.proposal.cognitive_context.as_ref().expect("context");
        assert_eq!(attached.materialization_id(), Some(materialization_id));
        assert_eq!(attached.admission_id(), context.admission_id());
        assert_eq!(attached.execution_id(), None);

        let mut events = CycleDecisionEvents::default();
        events.push(named);
        events.stamp_execution_lineage();
        assert_eq!(
            events.as_slice()[0]
                .proposal
                .cognitive_context
                .as_ref()
                .and_then(|ctx| ctx.execution_id()),
            None
        );

        let anonymous = identity_lost_before_dispatch_event(&boost, None);
        assert_eq!(anonymous.outcome, ActuatorDecisionOutcome::Blocked);
        assert_eq!(anonymous.detail, IDENTITY_LOST_BEFORE_DISPATCH);
        assert!(anonymous.proposal.cognitive_context.is_none());
        assert_eq!(
            anonymous.proposal.unified_intent.as_ref(),
            Some(&UnifiedIntent::from_root_action(&boost).unwrap())
        );
    }

    #[test]
    fn freeze_saga_restores_preparation_when_stop_fails() {
        let restore_called = Cell::new(false);
        let report = run_freeze_saga(
            || Ok(true),
            || Err("stop failed".to_string()),
            || {
                restore_called.set(true);
                Ok(())
            },
        );

        assert_eq!(
            report.state(),
            crate::engine::mediator::SagaState::Compensated
        );
        assert!(report.applied_step(0));
        assert!(report.compensated_step(0));
        assert!(restore_called.get());
    }

    #[test]
    fn freeze_saga_commit_never_runs_restore() {
        let report = run_freeze_saga(
            || Ok(true),
            || Ok(()),
            || -> Result<(), String> { panic!("committed freeze must not restore") },
        );

        assert!(report.committed());
        assert!(report.applied_step(0));
        assert!(report.applied_step(1));
    }

    #[test]
    fn freeze_saga_skips_restore_when_preparation_was_a_noop() {
        let report = run_freeze_saga(
            || Ok(false),
            || Err("stop failed".to_string()),
            || -> Result<(), String> { panic!("no-op preparation has nothing to restore") },
        );

        assert_eq!(
            report.state(),
            crate::engine::mediator::SagaState::Compensated
        );
        assert!(!report.applied_step(0));
        assert!(!report.compensated_step(0));
    }

    #[test]
    fn freeze_saga_marks_recovery_when_restore_fails() {
        let report = run_freeze_saga(
            || Ok(true),
            || Err("stop failed".to_string()),
            || Err("restore failed".to_string()),
        );

        assert_eq!(
            report.state(),
            crate::engine::mediator::SagaState::RecoveryRequired
        );
        assert_eq!(
            report
                .compensation_failure()
                .map(|(step, error)| (step, error.as_str())),
            Some((0, "restore failed"))
        );
    }

    fn make_caps() -> CapabilityReport {
        CapabilityReport {
            can_taskpolicy: false,
            can_sysctl: false,
            can_memorystatus: false,
            can_memory_pressure_send: false,
            can_mdutil: false,
            can_tmutil: false,
            is_root: false,
            p_core_count: Some(8),
            e_core_count: Some(4),
            unavailable: vec![],
            memorystatus_probe: None,
            task_for_pid_probe: None,
        }
    }

    /// Helper: run execute_actions with a temp journal and return outcomes.
    fn run(
        actions: Vec<RootAction>,
        learned_protected: &[String],
        learned_interactive: &[String],
    ) -> ExecuteOutcomes {
        let journal = std::env::temp_dir().join("apollo-test-execute-actions.jsonl");
        let mut frozen = HashSet::new();
        execute_actions(
            actions,
            &make_caps(),
            &journal,
            &mut frozen,
            learned_protected,
            learned_interactive,
            None,
            None,
            false,
            0.0,
            0.0,
            None,
            0.0,
        )
    }

    /// A PID unlikely to exist so SIGSTOP/setpriority don't land on a real process.
    /// Using PID 9_999_999 (exceeds typical macOS max PID of ~99_999).
    const GHOST_PID: u32 = 9_999_999;

    #[test]
    fn set_nice_reports_noop_at_existing_priority() {
        let pid = std::process::id();
        let current = unsafe {
            *libc::__error() = 0;
            libc::getpriority(libc::PRIO_PROCESS, pid)
        };
        assert_eq!(
            set_nice(
                pid,
                current,
                crate::engine::daemon_helpers::pid_start_time(pid)
            )
            .expect("same-priority set must be readable"),
            None
        );
    }

    #[test]
    fn boost_nice_result_never_converts_a_syscall_failure_into_noop() {
        assert!(matches!(
            classify_boost_nice_result(Ok(None)).unwrap(),
            BoostNiceMutation::AlreadySatisfied
        ));
        assert!(matches!(
            classify_boost_nice_result(Ok(Some(7))).unwrap(),
            BoostNiceMutation::Applied { prior: 7 }
        ));
        let error = classify_boost_nice_result(Err(anyhow::anyhow!("permission denied")))
            .expect_err("a syscall error must remain a failed actuation");
        assert!(error.to_string().contains("permission denied"));
    }

    #[test]
    fn boost_effects_are_short_lived() {
        assert_eq!(BOOST_EFFECT_TTL, std::time::Duration::from_secs(12));
    }

    #[test]
    fn boost_records_explicit_task_qos_for_ttl_rollback() {
        let pid = std::process::id();
        let birth = crate::engine::daemon_helpers::pid_start_time(pid);
        let effect = crate::engine::effect_ledger::AppliedEffect::TaskQoS { pid };

        record_boost_qos_effects(pid, birth, false, true);

        assert!(crate::engine::effect_ledger::is_global_owner(
            &effect,
            "boost: interactive task QoS"
        ));
        crate::engine::effect_ledger::forget_global(&effect);
    }

    #[test]
    fn unsupported_memory_pressure_channel_is_not_counted_as_applied() {
        let pid = std::process::id();
        let identity = ProcessIdentity::from_pid(pid).expect("test process identity");
        let outcomes = run(
            vec![RootAction::SetMemorystatus {
                pid,
                start_sec: identity.start_sec,
                start_usec: identity.start_usec,
                priority: -1,
                reason: "test unsupported kernel channel".to_string(),
                decision_reason: DecisionReason::PressureContext,
            }],
            &[],
            &[],
        );
        assert_eq!(outcomes.paging_hints_applied, 0);
        // 2026-08-23: the skip is now named for the absence of *any* relief
        // mechanism rather than for one missing sysctl, because the executor
        // asks the lever what this host offers instead of demanding a single
        // channel. The fixture is unprivileged with no task_for_pid probe, so
        // the lever genuinely has nothing to offer. The invariant under test
        // is unchanged: absence must surface as a blocked action, never as a
        // silent zero.
        assert!(
            outcomes
                .top_skipped
                .iter()
                .any(|reason| reason.starts_with("no-relief-mechanism:")),
            "unsupported channel must be visible as a blocked action, got {:?}",
            outcomes.top_skipped
        );
        assert_eq!(outcomes.decision_events.as_slice().len(), 1);
        assert_eq!(
            outcomes.decision_events.as_slice()[0].outcome,
            crate::engine::decision_ledger::ActuatorDecisionOutcome::Blocked
        );
    }

    #[test]
    fn unavailable_sysctl_capability_has_an_explicit_skip_reason() {
        let outcomes = run(
            vec![RootAction::set_sysctl(
                "vm.compressor_eval_period_in_msecs",
                "250",
                "test capability gate",
                DecisionReason::PressureContext,
            )],
            &[],
            &[],
        );

        assert_eq!(outcomes.sysctl_applied, 0);
        assert!(outcomes.top_skipped.iter().any(|reason| {
            reason == "sysctl-capability-unavailable:vm.compressor_eval_period_in_msecs"
        }));
        assert!(matches!(
            outcomes.audit_traces.as_slice(),
            [PolicyDecisionTrace {
                applied: false,
                block_reason: Some(BlockReason::SysctlFailed),
                ..
            }]
        ));
        assert_eq!(
            outcomes.decision_events.as_slice()[0].outcome,
            crate::engine::decision_ledger::ActuatorDecisionOutcome::Blocked
        );
    }

    #[test]
    fn numeric_sysctl_postcondition_requires_exact_value() {
        let i32_value = sysctl_direct::NumericSysctlValue {
            value: 100,
            width: sysctl_direct::NumericSysctlWidth::I32,
        };
        let i64_value = sysctl_direct::NumericSysctlValue {
            value: 100,
            width: sysctl_direct::NumericSysctlWidth::I64,
        };
        assert!(sysctl_postcondition_matches(100, Some(i32_value)));
        assert!(sysctl_postcondition_matches(100, Some(i64_value)));
        assert!(!sysctl_postcondition_matches(
            100,
            Some(sysctl_direct::NumericSysctlValue {
                value: 101,
                width: sysctl_direct::NumericSysctlWidth::I32,
            })
        ));
        assert!(!sysctl_postcondition_matches(100, None));
    }

    #[test]
    fn numeric_sysctl_transaction_does_not_overwrite_a_mismatching_live_value() {
        use std::cell::Cell;

        let live = Cell::new(100_i64);
        let width = sysctl_direct::NumericSysctlWidth::I64;
        let before = sysctl_direct::NumericSysctlValue { value: 100, width };
        let outcome = run_numeric_sysctl_transaction_with(
            before,
            200,
            || {
                Some(sysctl_direct::NumericSysctlValue {
                    value: live.get(),
                    width,
                })
            },
            |value, _| {
                live.set(if value == 200 { 201 } else { value });
                Ok(())
            },
        );

        assert_eq!(
            outcome,
            NumericSysctlTransaction::Uncertain(Some(sysctl_direct::NumericSysctlValue {
                value: 201,
                width,
            }))
        );
        assert_eq!(live.get(), 201);
    }

    #[test]
    fn uncertain_sysctl_compensation_is_not_a_confirmed_apply() {
        let uncertain =
            NumericSysctlTransaction::Uncertain(Some(sysctl_direct::NumericSysctlValue {
                value: 201,
                width: sysctl_direct::NumericSysctlWidth::I64,
            }));
        assert!(!numeric_sysctl_transaction_confirmed(&uncertain));
        let error = anyhow::anyhow!(
            "sysctl reconciliation: state uncertain after failed compensation: vm.compressor_eval_period_in_msecs=500 observed=201"
        );
        assert_eq!(
            root_action_outcome(
                numeric_sysctl_transaction_confirmed(&uncertain),
                &Err(error),
                None,
                None,
            ),
            crate::engine::decision_ledger::ActuatorDecisionOutcome::Failed
        );
    }

    #[test]
    fn numeric_sysctl_transaction_rejects_a_changed_precondition() {
        let width = sysctl_direct::NumericSysctlWidth::I32;
        let before = sysctl_direct::NumericSysctlValue { value: 100, width };
        let writes = std::cell::Cell::new(0_u32);
        let outcome = run_numeric_sysctl_transaction_with(
            before,
            200,
            || Some(sysctl_direct::NumericSysctlValue { value: 101, width }),
            |_, _| {
                writes.set(writes.get() + 1);
                Ok(())
            },
        );

        assert_eq!(outcome, NumericSysctlTransaction::PreconditionChanged);
        assert_eq!(writes.get(), 0);
    }

    #[test]
    fn a_refused_sysctl_write_keeps_the_errno() {
        let width = sysctl_direct::NumericSysctlWidth::I32;
        let before = sysctl_direct::NumericSysctlValue { value: 100, width };
        let outcome = run_numeric_sysctl_transaction_with(
            before,
            200,
            || Some(before),
            |_, _| Err(libc::EPERM),
        );

        assert_eq!(outcome, NumericSysctlTransaction::WriteFailed(libc::EPERM));
    }

    #[test]
    fn abandoned_numeric_sysctl_receipt_restores_a_late_applied_write() {
        let width = sysctl_direct::NumericSysctlWidth::I64;
        let before = sysctl_direct::NumericSysctlValue { value: 100, width };
        let live = std::cell::Cell::new(200_i64);
        let (reply, abandoned) = std::sync::mpsc::channel();
        drop(abandoned);

        deliver_numeric_sysctl_transaction_with(
            reply,
            NumericSysctlTransaction::Applied(sysctl_direct::NumericSysctlValue {
                value: 200,
                width,
            }),
            before,
            || {
                Some(sysctl_direct::NumericSysctlValue {
                    value: live.get(),
                    width,
                })
            },
            |value, _| {
                live.set(value);
                true
            },
        );

        assert_eq!(live.get(), before.value);
    }

    #[test]
    fn abandoned_numeric_sysctl_receipt_never_overwrites_a_new_owner() {
        let width = sysctl_direct::NumericSysctlWidth::I64;
        let before = sysctl_direct::NumericSysctlValue { value: 100, width };
        let live = std::cell::Cell::new(300_i64);
        let writes = std::cell::Cell::new(0_u32);
        let (reply, abandoned) = std::sync::mpsc::channel();
        drop(abandoned);

        deliver_numeric_sysctl_transaction_with(
            reply,
            NumericSysctlTransaction::Applied(sysctl_direct::NumericSysctlValue {
                value: 200,
                width,
            }),
            before,
            || {
                Some(sysctl_direct::NumericSysctlValue {
                    value: live.get(),
                    width,
                })
            },
            |value, _| {
                writes.set(writes.get() + 1);
                live.set(value);
                true
            },
        );

        assert_eq!(live.get(), 300);
        assert_eq!(writes.get(), 0);
    }

    #[test]
    fn binary_i32_value_is_reported_as_decimal_not_ascii() {
        let raw = 100_i32.to_ne_bytes();
        let decoded = i32::from_ne_bytes(raw);

        assert_eq!(decoded.to_string(), "100");
        assert_ne!(decoded.to_string(), "d");
    }

    #[test]
    fn memorystatus_stale_identity_is_an_exact_blocked_receipt() {
        let mut caps = make_caps();
        caps.can_memory_pressure_send = true;
        let journal = std::env::temp_dir().join("apollo-test-memorystatus-failure.jsonl");
        let mut frozen = HashSet::new();

        let outcomes = execute_actions(
            vec![RootAction::SetMemorystatus {
                pid: GHOST_PID,
                start_sec: 1,
                start_usec: 1,
                priority: -1,
                reason: "force missing-pid write".to_string(),
                decision_reason: DecisionReason::PressureContext,
            }],
            &caps,
            &journal,
            &mut frozen,
            &[],
            &[],
            None,
            None,
            false,
            0.8,
            0.0,
            None,
            0.0,
        );

        assert_eq!(outcomes.failures, 0);
        assert_eq!(
            outcomes.decision_events.as_slice()[0].outcome,
            ActuatorDecisionOutcome::Blocked
        );
    }

    #[test]
    fn name_only_quarantine_apply_and_release_are_blocked() {
        let outcomes = run(
            vec![
                RootAction::QuarantineDaemon {
                    daemon: "apollo-daemon-that-does-not-exist".to_string(),
                    active: true,
                    reason: "name only".to_string(),
                    decision_reason: DecisionReason::PressureContext,
                },
                RootAction::QuarantineDaemon {
                    daemon: "apollo-daemon-that-does-not-exist".to_string(),
                    active: false,
                    reason: "name only".to_string(),
                    decision_reason: DecisionReason::PressureContext,
                },
            ],
            &[],
            &[],
        );

        assert_eq!(outcomes.failures, 0);
        assert_eq!(outcomes.decision_events.as_slice().len(), 2);
        assert!(outcomes
            .decision_events
            .as_slice()
            .iter()
            .all(|event| { event.outcome == ActuatorDecisionOutcome::Blocked }));
    }

    #[test]
    fn departed_thread_is_blocked_without_failed_receipt() {
        let pid = std::process::id();
        let identity = ProcessIdentity::from_pid(pid).expect("current process identity");
        let name = process_identity::proc_name_for_pid(pid).expect("current process name");
        let qos = std::sync::Arc::new(std::sync::Mutex::new(MachQoSManager::new()));
        let mut caps = make_caps();
        caps.can_taskpolicy = true;
        let journal = std::env::temp_dir().join("apollo-test-thread-qos-failure.jsonl");
        let mut frozen = HashSet::new();

        let outcomes = execute_actions(
            vec![RootAction::SetThreadQoS {
                pid,
                name,
                thread_id: u64::MAX,
                tier: "utility".to_string(),
                affinity_tag: None,
                reason: "force invalid thread index".to_string(),
                decision_reason: DecisionReason::PressureContext,
                start_sec: identity.start_sec,
                start_usec: identity.start_usec,
            }],
            &caps,
            &journal,
            &mut frozen,
            &[],
            &[],
            Some(&qos),
            None,
            false,
            0.0,
            0.0,
            None,
            0.0,
        );

        assert_eq!(outcomes.failures, 0);
        assert_eq!(
            outcomes.decision_events.as_slice()[0].outcome,
            ActuatorDecisionOutcome::Blocked
        );
    }

    #[test]
    fn nice_fallback_is_limited_to_restricted_interactive_thread_qos() {
        let restricted = crate::engine::mach_qos::ThreadQoSOutcome::from_diagnostics(
            crate::engine::mach_qos::MachQoSDiagnostics {
                task_for_pid: Some(crate::engine::mach_qos::mach_sys::KERN_FAILURE),
                terminal: crate::engine::mach_qos::MachQoSTerminal::TaskAccessFailed,
                ..Default::default()
            },
        );
        let invalid_index = crate::engine::mach_qos::ThreadQoSOutcome::from_diagnostics(
            crate::engine::mach_qos::MachQoSDiagnostics {
                task_for_pid: Some(crate::engine::mach_qos::mach_sys::KERN_SUCCESS),
                thread_enumeration: Some(crate::engine::mach_qos::mach_sys::KERN_SUCCESS),
                terminal: crate::engine::mach_qos::MachQoSTerminal::ThreadIndexOutOfRange,
                ..Default::default()
            },
        );
        let policy_restricted = crate::engine::mach_qos::ThreadQoSOutcome::from_diagnostics(
            crate::engine::mach_qos::MachQoSDiagnostics {
                task_for_pid: Some(crate::engine::mach_qos::mach_sys::KERN_SUCCESS),
                thread_enumeration: Some(crate::engine::mach_qos::mach_sys::KERN_SUCCESS),
                thread_latency_policy_set: Some(
                    crate::engine::mach_qos::mach_sys::KERN_PROTECTION_FAILURE,
                ),
                thread_throughput_policy_set: Some(
                    crate::engine::mach_qos::mach_sys::KERN_PROTECTION_FAILURE,
                ),
                terminal: crate::engine::mach_qos::MachQoSTerminal::PolicySetCompleted,
            },
        );

        assert!(should_use_thread_qos_nice_fallback(
            ThreadTier::Interactive,
            &restricted
        ));
        assert!(!should_use_thread_qos_nice_fallback(
            ThreadTier::Background,
            &restricted
        ));
        assert!(!should_use_thread_qos_nice_fallback(
            ThreadTier::Interactive,
            &invalid_index
        ));
        assert!(!should_use_thread_qos_nice_fallback(
            ThreadTier::Interactive,
            &policy_restricted
        ));
        let cached_block = crate::engine::mach_qos::ThreadQoSOutcome::from_diagnostics(
            crate::engine::mach_qos::MachQoSDiagnostics {
                terminal: crate::engine::mach_qos::MachQoSTerminal::PermanentlyBlocked,
                ..Default::default()
            },
        );
        assert!(!should_use_thread_qos_nice_fallback(
            ThreadTier::Interactive,
            &cached_block
        ));
    }

    #[test]
    fn thread_qos_nice_fallback_stays_conservative_and_short_lived() {
        assert_eq!(THREAD_QOS_NICE_FALLBACK, -2);
        assert_eq!(THREAD_QOS_FALLBACK_TTL, std::time::Duration::from_secs(12));
    }

    #[test]
    fn spotlight_direct_queueing_without_saga_is_rejected_not_pending() {
        let commands = crate::engine::daemon_helpers::AsyncCommandQueue::new();
        let mut caps = make_caps();
        caps.can_mdutil = true;
        let journal = std::env::temp_dir().join("apollo-test-spotlight-pending.jsonl");
        let mut frozen = HashSet::new();

        let outcomes = execute_actions(
            vec![RootAction::ToggleSpotlight {
                enabled: false,
                reason: "test asynchronous completion".to_string(),
                decision_reason: DecisionReason::PressureContext,
            }],
            &caps,
            &journal,
            &mut frozen,
            &[],
            &[],
            None,
            Some(&commands),
            false,
            0.0,
            0.0,
            None,
            0.0,
        );

        assert_eq!(outcomes.decision_events.as_slice().len(), 1);
        assert_eq!(
            outcomes.decision_events.as_slice()[0].outcome,
            ActuatorDecisionOutcome::Failed
        );
        assert!(outcomes.decision_events.as_slice()[0]
            .correlation_id
            .is_none());
        assert!(matches!(
            outcomes.decision_events.as_slice()[0]
                .proposal
                .unified_intent,
            Some(crate::engine::cognitive_contract::UnifiedIntent::Spotlight(
                _
            ))
        ));
        assert_eq!(outcomes.failures, 1);
    }

    #[test]
    fn self_boost_is_a_protected_block_not_a_fake_noop() {
        let journal = std::env::temp_dir().join("apollo-test-boost-no-mutation.jsonl");
        let _ = std::fs::remove_file(&journal);
        let pid = std::process::id();
        let mut frozen = HashSet::new();

        let outcomes = execute_actions(
            vec![RootAction::BoostProcess {
                pid,
                name: "apollo-optimizer-test".to_string(),
                reason: "self-protection no-op".to_string(),
                decision_reason: DecisionReason::PressureContext,
                start_sec: 0,
                start_usec: 0,
            }],
            &make_caps(),
            &journal,
            &mut frozen,
            &[],
            &[],
            None,
            None,
            false,
            0.0,
            0.0,
            None,
            0.0,
        );

        assert!(
            matches!(
                outcomes.audit_traces.as_slice(),
                [PolicyDecisionTrace {
                    applied: false,
                    block_reason: Some(BlockReason::ProtectedProcess),
                    ..
                }]
            ),
            "unexpected traces: {:#?}",
            outcomes.audit_traces
        );
        assert_eq!(
            outcomes.decision_events.as_slice()[0].outcome,
            crate::engine::decision_ledger::ActuatorDecisionOutcome::Blocked
        );
        let entries = crate::engine::journal::read_journal(&journal).expect("read journal");
        assert!(
            entries.is_empty(),
            "expected protected self-boost to skip journal I/O"
        );
    }

    #[test]
    fn batched_unfreeze_removes_dead_pids_from_frozen_set() {
        // Regression test for the fast-path unfreeze pre-pass: even with the
        // pre-pass sending SIGCONT first, the main loop must still run and
        // the frozen-set bookkeeping must still be correct for dead pids.
        // Dead pids should be removed from the frozen set; counters must match.
        let journal = std::env::temp_dir().join("apollo-test-batched-unfreeze.jsonl");
        let mut frozen: HashSet<u32> = (GHOST_PID..GHOST_PID + 5).collect();
        let actions: Vec<RootAction> = (GHOST_PID..GHOST_PID + 5)
            .map(|pid| RootAction::UnfreezeProcess {
                pid,
                name: format!("ghost-{pid}"),
                reason: "test".to_string(),
                decision_reason: DecisionReason::PressureContext,
                start_sec: 0,
                start_usec: 0,
            })
            .collect();
        let outcomes = execute_actions(
            actions,
            &make_caps(),
            &journal,
            &mut frozen,
            &[],
            &[],
            None,
            None,
            false,
            0.0,
            0.0,
            None,
            0.0,
        );
        // All 5 ghost pids are dead → should be removed from frozen set.
        // unfreezes_applied stays 0 because the live-branch (which increments
        // the counter) never runs for dead pids — but the frozen set MUST be
        // cleaned up so the daemon doesn't get stuck thinking they're still
        // frozen forever.
        assert!(
            frozen.is_empty(),
            "dead pids must be removed from frozen set, still holds: {frozen:?}"
        );
        assert_eq!(outcomes.failures, 0);
    }

    #[test]
    fn unfreeze_with_recycled_identity_never_counts_as_applied() {
        let pid = std::process::id();
        let identity = ProcessIdentity::from_pid(pid).expect("test process identity");
        let name = process_identity::proc_name_for_pid(pid).expect("test process name");
        let journal = std::env::temp_dir().join("apollo-test-unfreeze-pid-recycle.jsonl");
        let _ = std::fs::remove_file(&journal);
        let mut frozen = HashSet::from([pid]);
        let wrong_start = identity.start_sec.saturating_add(1).max(1);

        let outcomes = execute_actions(
            vec![RootAction::unfreeze_full(
                pid,
                name,
                "recycled identity regression",
                wrong_start,
                identity.start_usec,
                DecisionReason::CriticalBypass,
            )],
            &make_caps(),
            &journal,
            &mut frozen,
            &[],
            &[],
            None,
            None,
            false,
            0.0,
            0.0,
            None,
            0.0,
        );

        assert!(frozen.is_empty(), "stale frozen ownership must be removed");
        assert_eq!(outcomes.unfreezes_applied, 0);
        assert_eq!(outcomes.failures, 0);
        assert!(matches!(
            outcomes.audit_traces.as_slice(),
            [PolicyDecisionTrace {
                applied: false,
                block_reason: Some(BlockReason::PidRecycled),
                ..
            }]
        ));
        let entries = crate::engine::journal::read_journal(&journal).expect("read journal");
        let entry = entries.last().expect("stale unfreeze journal entry");
        assert!(
            !entry.success,
            "blocked thaw must not be journaled as success"
        );
        assert!(entry.rationale.is_none());
    }

    /// Phase 5.3 wiring proof (TODO closeout 2026-06-11): a successful action
    /// carried through `execute_actions` must end up journaled WITH a
    /// structured `Rationale` attached at the cycle-wide chokepoint. We use
    /// `dry_run=true` so a ghost PID counts as a clean success without
    /// touching any real process, then read the journal back and assert the
    /// rationale is present and reflects the action's own metadata.
    #[test]
    fn successful_action_journals_a_rationale() {
        use crate::engine::journal::read_journal;

        let journal = std::env::temp_dir().join("apollo-test-rationale-wiring.jsonl");
        // Start from a clean slate so we only observe this cycle's entries.
        let _ = std::fs::remove_file(&journal);

        let attached_before = crate::engine::lse_counters::LSE_COUNTERS
            .journal_rationales_attached_total
            .load(std::sync::atomic::Ordering::Relaxed);

        let mut frozen: HashSet<u32> = [GHOST_PID].into_iter().collect();
        let outcomes = execute_actions(
            vec![RootAction::UnfreezeProcess {
                pid: GHOST_PID,
                name: "ghost-rationale".to_string(),
                reason: "pressure=0.81,swap_gb=2.1".to_string(),
                decision_reason: DecisionReason::CriticalBypass,
                start_sec: 0,
                start_usec: 0,
            }],
            &make_caps(),
            &journal,
            &mut frozen,
            &[],
            &[],
            None,
            None,
            true, // dry_run → ghost PID succeeds without a real process
            0.0,
            0.0,
            None,
            0.0,
        );
        assert_eq!(outcomes.failures, 0, "dry-run unfreeze must not fail");
        assert!(
            outcomes.audit_traces.iter().all(|trace| !trace.applied),
            "dry-run journal success must not masquerade as a real mutation"
        );

        let entries = read_journal(&journal).expect("read back journal");
        let entry = entries
            .iter()
            .find(|e| matches!(e.action, RootAction::UnfreezeProcess { .. }))
            .expect("the unfreeze action must be journaled");

        assert!(
            entry.success,
            "dry-run unfreeze must be recorded as success"
        );
        let rationale = entry
            .rationale
            .as_ref()
            .expect("successful action must carry a Rationale (Phase 5.3 wiring)");

        // The rationale's fields are built from the action's own metadata at
        // the chokepoint — verify the wiring threads them through faithfully.
        assert_eq!(
            rationale.action_class, "unfreeze",
            "action_class must match RootAction::action_class()"
        );
        assert!(
            rationale.trigger.contains("CriticalBypass"),
            "trigger must reflect the action's DecisionReason, got: {}",
            rationale.trigger
        );
        assert_eq!(
            rationale.evidence, "pressure=0.81,swap_gb=2.1",
            "evidence must be the action's reason payload"
        );

        // The LSE counter must have advanced for the attachment so telemetry
        // stays observable in runtime_metrics.json (silent-telemetry-death guard).
        let attached_after = crate::engine::lse_counters::LSE_COUNTERS
            .journal_rationales_attached_total
            .load(std::sync::atomic::Ordering::Relaxed);
        assert!(
            attached_after > attached_before,
            "journal_rationale_attached_total must increment on a rationale'd entry"
        );

        let _ = std::fs::remove_file(&journal);
    }

    // ── learned_interactive skips (BUG-07) ────────────────────────────────────

    #[test]
    fn throttle_skips_learned_interactive_process() {
        let interactive = vec!["MyInteractiveApp".to_string()];
        let outcomes = run(
            vec![RootAction::ThrottleProcess {
                pid: GHOST_PID,
                name: "MyInteractiveApp".to_string(),
                aggressive: false,
                reason: "test".to_string(),
                decision_reason: DecisionReason::PressureContext,
                start_sec: 0,
                start_usec: 0,
            }],
            &[],
            &interactive,
        );
        assert_eq!(
            outcomes.throttles_applied, 0,
            "learned_interactive process must not be throttled"
        );
        assert!(
            outcomes
                .top_skipped
                .iter()
                .any(|s| s.contains("MyInteractiveApp")),
            "skip reason must mention the process name"
        );
    }

    #[test]
    fn freeze_skips_learned_interactive_process() {
        let interactive = vec!["MyInteractiveApp".to_string()];
        let outcomes = run(
            vec![RootAction::FreezeProcess {
                pid: GHOST_PID,
                name: "MyInteractiveApp".to_string(),
                reason: "test".to_string(),
                decision_reason: DecisionReason::PressureContext,
                start_sec: 0,
                start_usec: 0,
            }],
            &[],
            &interactive,
        );
        assert_eq!(
            outcomes.freezes_applied, 0,
            "learned_interactive process must not be frozen"
        );
        assert!(
            outcomes
                .top_skipped
                .iter()
                .any(|s| s.contains("MyInteractiveApp")),
            "skip reason must mention the process name"
        );
    }

    #[test]
    fn throttle_skips_learned_interactive_case_insensitive() {
        // Pattern stored lowercase; process name has mixed case — must still skip.
        let interactive = vec!["myinteractiveapp".to_string()];
        let outcomes = run(
            vec![RootAction::ThrottleProcess {
                pid: GHOST_PID,
                name: "MyInteractiveApp".to_string(),
                aggressive: false,
                reason: "test".to_string(),
                start_sec: 0,
                start_usec: 0,
                decision_reason: DecisionReason::PressureContext,
            }],
            &[],
            &interactive,
        );
        assert_eq!(outcomes.throttles_applied, 0);
    }

    #[test]
    fn throttle_skips_learned_protected_process() {
        let protected = vec!["MyProtectedDaemon".to_string()];
        let outcomes = run(
            vec![RootAction::ThrottleProcess {
                pid: GHOST_PID,
                name: "MyProtectedDaemon".to_string(),
                aggressive: false,
                reason: "test".to_string(),
                start_sec: 0,
                start_usec: 0,
                decision_reason: DecisionReason::PressureContext,
            }],
            &protected,
            &[],
        );
        assert_eq!(outcomes.throttles_applied, 0);
    }
}

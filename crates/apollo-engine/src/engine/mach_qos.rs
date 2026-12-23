//! Mach QoS and Task Policy — M1-native process and thread scheduling
//!
//! On M1/macOS, frequency scaling is not accessible from userspace.
//! The correct lever is the Mach scheduler's Quality of Service (QoS):
//!
//!  QOS_CLASS_USER_INTERACTIVE  → P-Cores (Firestorm), highest throughput
//!  QOS_CLASS_USER_INITIATED    → P-Cores, slightly lower priority
//!  QOS_CLASS_DEFAULT           → scheduler decides
//!  QOS_CLASS_UTILITY           → mix, reduced energy impact flag
//!  QOS_CLASS_BACKGROUND        → E-Cores (Icestorm) ONLY + throttled I/O
//!
//! Additionally, task_policy_set(TASK_CATEGORY_POLICY) can mark an entire
//! process as "background", which forces all its threads to E-Cores.
//!
//! Phase 1 adds thread-level scheduling: enumerate threads within a process
//! and apply per-thread QoS policies to route hot threads to P-cores and
//! cold threads to E-cores within the same process.
//!
//! Phase 2 adds direct Mach syscalls for latency/throughput QoS tiers,
//! replacing fork/exec of `/usr/sbin/taskpolicy` (~5ms → ~50µs per call).
//!
//! Requirements:
//!   - The daemon must run as root to call task_for_pid() on other processes.
//!   - Root is not sufficient for every task port; SIP and macOS protections
//!     remain authoritative. Scheduling hints do not pin physical P/E cores.

use std::collections::{HashMap, HashSet};

#[cfg(any(target_os = "macos", test))]
fn write_qos_if_changed_with<Read, Write>(
    requested: (i32, i32),
    mut read: Read,
    mut write: Write,
) -> Result<bool, i32>
where
    Read: FnMut() -> Option<(i32, i32)>,
    Write: FnMut() -> Result<(), i32>,
{
    if read() == Some(requested) {
        return Ok(false);
    }
    write().map(|()| true)
}

#[cfg(target_os = "macos")]
fn read_task_qos_policy(port: ffi::MachPortT) -> Option<ffi::TaskQosPolicy> {
    let mut policy = ffi::TaskQosPolicy {
        task_latency_qos_tier: 0,
        task_throughput_qos_tier: 0,
    };
    let mut count = mach_sys::TASK_QOS_POLICY_COUNT;
    let mut get_default = 0;
    // XNU TASK_OVERRIDE_QOS_POLICY returns the requested override, not a
    // guessed scheduler residency or a potentially stale userspace cache.
    let kr = unsafe {
        ffi::task_policy_get(
            port,
            mach_sys::TASK_POLICY_QOS,
            &mut policy as *mut _ as *mut std::ffi::c_void,
            &mut count,
            &mut get_default,
        )
    };
    (kr == mach_sys::KERN_SUCCESS && count == mach_sys::TASK_QOS_POLICY_COUNT && get_default == 0)
        .then_some(policy)
}

#[cfg(target_os = "macos")]
fn write_task_qos_policy_if_changed(
    port: ffi::MachPortT,
    policy: &ffi::TaskQosPolicy,
    probe_readback: bool,
) -> Result<bool, i32> {
    write_qos_if_changed_with(
        (
            policy.task_latency_qos_tier,
            policy.task_throughput_qos_tier,
        ),
        || {
            probe_readback
                .then(|| read_task_qos_policy(port))
                .flatten()
                .map(|p| (p.task_latency_qos_tier, p.task_throughput_qos_tier))
        },
        || {
            let kr = unsafe {
                ffi::task_policy_set(
                    port,
                    mach_sys::TASK_POLICY_QOS,
                    policy as *const _ as *const std::ffi::c_void,
                    mach_sys::TASK_QOS_POLICY_COUNT,
                )
            };
            if kr == mach_sys::KERN_SUCCESS {
                Ok(())
            } else {
                Err(kr)
            }
        },
    )
}

// ── Low-level FFI ─────────────────────────────────────────────────────────────

/// Subset of Mach constants used here.
// Made `pub` (was private) to expose AFFINITY_TAG_* constants for
// downstream consumers (decide_actions.rs Phase B 2026-05-06).
// All other constants in this module are equally Apple-ABI public values.
pub mod mach_sys {
    #![allow(non_upper_case_globals, dead_code)]

    pub const KERN_SUCCESS: i32 = 0;
    pub const KERN_PROTECTION_FAILURE: i32 = 2;
    pub const KERN_NO_SPACE: i32 = 3;
    pub const KERN_INVALID_ARGUMENT: i32 = 4;
    pub const KERN_FAILURE: i32 = 5;
    pub const KERN_RESOURCE_SHORTAGE: i32 = 6;
    pub const KERN_NO_ACCESS: i32 = 8;
    pub const MACH_PORT_NULL: u32 = 0;

    /// task_category_policy role values
    pub const TASK_UNSPECIFIED: i32 = 0;
    pub const TASK_FOREGROUND_APPLICATION: i32 = 1;
    pub const TASK_BACKGROUND_APPLICATION: i32 = 2;
    pub const TASK_CONTROL_APPLICATION: i32 = 3;
    pub const TASK_GRAPHICS_SERVER: i32 = 4;
    pub const TASK_THROTTLE_APPLICATION: i32 = 5;
    pub const TASK_NONUI_APPLICATION: i32 = 6;

    pub const TASK_CATEGORY_POLICY: i32 = 1;
    pub const TASK_CATEGORY_POLICY_COUNT: u32 = 1;

    // Thread policy flavors
    pub const THREAD_LATENCY_QOS_POLICY: i32 = 7;
    // MacOSX.sdk mach/thread_policy.h: 5 is THREAD_BACKGROUND_POLICY;
    // THREAD_THROUGHPUT_QOS_POLICY is 8. The old flavor could mutate
    // background policy instead of throughput if the r18 veto were lifted.
    pub const THREAD_THROUGHPUT_QOS_POLICY: i32 = 8;
    pub const THREAD_LATENCY_QOS_POLICY_COUNT: u32 = 1;
    pub const THREAD_THROUGHPUT_QOS_POLICY_COUNT: u32 = 1;

    // Thread affinity groups. Equal nonzero tags ask XNU to co-locate related
    // threads for cache locality; numeric values do NOT name P/E clusters.
    // QoS latency/throughput tiers are the supported heterogeneous-scheduler
    // signal. Keep the old aliases for persisted action compatibility only.
    pub const THREAD_AFFINITY_POLICY: i32 = 4;
    pub const THREAD_AFFINITY_POLICY_COUNT: u32 = 1;
    pub const AFFINITY_TAG_NONE: u32 = 0;
    pub const AFFINITY_TAG_P_CLUSTER: u32 = 1;
    pub const AFFINITY_TAG_E_CLUSTER: u32 = 2;

    // Task-level QoS flavors (for direct latency/throughput QoS)
    pub const TASK_POLICY_QOS: i32 = 9;
    pub const TASK_BASE_QOS_POLICY: i32 = 8;
    /// XNU derives this as `sizeof(task_qos_policy_data_t) / sizeof(integer_t)`
    /// and `task_policy_set` returns KERN_INVALID_ARGUMENT when the caller
    /// passes less. `task_qos_policy_data_t` holds two integers, so a
    /// hardcoded 1 rejected every task QoS write. Derived here so it cannot
    /// drift from the struct again.
    pub const TASK_QOS_POLICY_COUNT: u32 =
        (std::mem::size_of::<super::ffi::TaskQosPolicy>() / std::mem::size_of::<i32>()) as u32;

    // Latency / throughput QoS tiers.
    //
    // These are NOT plain descending bytes. `mach/task_policy.h` encodes them
    // as `(class << 16) | (n + 1)`, with class 0xFF for latency and 0xFE for
    // throughput. `task_qos_policy_validate` in XNU range-checks against
    // TIER_0..TIER_5 and returns KERN_INVALID_ARGUMENT otherwise, so the old
    // 0xFF..0xFA bytes were rejected on every call.
    const LATENCY_QOS_CLASS: i32 = 0xFF << 16;
    const THROUGHPUT_QOS_CLASS: i32 = 0xFE << 16;

    pub const LATENCY_QOS_TIER_UNSPECIFIED: i32 = 0;
    pub const LATENCY_QOS_TIER_0: i32 = LATENCY_QOS_CLASS | 1; // Interactive
    pub const LATENCY_QOS_TIER_1: i32 = LATENCY_QOS_CLASS | 2;
    pub const LATENCY_QOS_TIER_2: i32 = LATENCY_QOS_CLASS | 3;
    pub const LATENCY_QOS_TIER_3: i32 = LATENCY_QOS_CLASS | 4; // Background
    pub const LATENCY_QOS_TIER_4: i32 = LATENCY_QOS_CLASS | 5;
    pub const LATENCY_QOS_TIER_5: i32 = LATENCY_QOS_CLASS | 6;

    pub const THROUGHPUT_QOS_TIER_UNSPECIFIED: i32 = 0;
    pub const THROUGHPUT_QOS_TIER_0: i32 = THROUGHPUT_QOS_CLASS | 1; // High
    pub const THROUGHPUT_QOS_TIER_1: i32 = THROUGHPUT_QOS_CLASS | 2;
    pub const THROUGHPUT_QOS_TIER_2: i32 = THROUGHPUT_QOS_CLASS | 3;
    pub const THROUGHPUT_QOS_TIER_3: i32 = THROUGHPUT_QOS_CLASS | 4;
    pub const THROUGHPUT_QOS_TIER_4: i32 = THROUGHPUT_QOS_CLASS | 5;
    pub const THROUGHPUT_QOS_TIER_5: i32 = THROUGHPUT_QOS_CLASS | 6;

    // Task suppression (App Nap)
    pub const TASK_SUPPRESSION_POLICY: i32 = 3;
    pub const TASK_SUPPRESSION_POLICY_COUNT: u32 = 9;

    // Real-time thread scheduling
    pub const THREAD_TIME_CONSTRAINT_POLICY: i32 = 2;
    pub const THREAD_TIME_CONSTRAINT_POLICY_COUNT: u32 = 4;
    /// mach/thread_policy.h: THREAD_EXTENDED_POLICY (flavor 1) with
    /// timeshare=1 is the canonical "leave the realtime band, return to
    /// timeshare scheduling" revert (used by Chromium/WebKit audio code).
    pub const THREAD_EXTENDED_POLICY: i32 = 1;
    pub const THREAD_EXTENDED_POLICY_COUNT: u32 = 1;

    // Thread info flavors
    pub const THREAD_BASIC_INFO: u32 = 3;
    pub const THREAD_BASIC_INFO_COUNT: u32 = 10; // sizeof(thread_basic_info) / sizeof(i32)

    // Thread run states
    pub const TH_STATE_RUNNING: i32 = 1;
    pub const TH_STATE_STOPPED: i32 = 2;
    pub const TH_STATE_WAITING: i32 = 3;
    pub const TH_STATE_UNINTERRUPTIBLE: i32 = 4;
    pub const TH_STATE_HALTED: i32 = 5;
}

#[cfg(target_os = "macos")]
mod ffi {
    use libc::{c_int, c_uint, c_void, pid_t};

    pub type MachPortT = c_uint;
    pub type KernReturnT = c_int;
    pub type TaskPolicyFlavorT = c_int;
    pub type MachMsgTypeNumberT = c_uint;

    #[repr(C)]
    pub struct TaskCategoryPolicy {
        pub role: c_int,
    }

    /// task_qos_policy for latency/throughput QoS.
    #[repr(C)]
    pub struct TaskQosPolicy {
        pub task_latency_qos_tier: c_int,
        pub task_throughput_qos_tier: c_int,
    }

    /// thread_affinity_policy_data_t — single u32 affinity tag.
    /// Threads with same tag → kernel clusters them on the same cluster
    /// (best-effort hint, not enforced). [Apple TN: ARM big.LITTLE QoS]
    #[repr(C)]
    pub struct ThreadAffinityPolicy {
        pub affinity_tag: c_uint,
    }

    /// thread_basic_info structure for thread_info().
    #[repr(C)]
    pub struct ThreadBasicInfo {
        pub user_time_seconds: c_int,
        pub user_time_microseconds: c_int,
        pub system_time_seconds: c_int,
        pub system_time_microseconds: c_int,
        pub cpu_usage: c_int, // 0–1000 fixed-point per-core
        pub policy: c_int,
        pub run_state: c_int,
        pub flags: c_int,
        pub suspend_count: c_int,
        pub sleep_time: c_int,
    }

    /// thread_latency_qos_policy for per-thread latency QoS.
    #[repr(C)]
    pub struct ThreadLatencyQosPolicy {
        pub thread_latency_qos_tier: c_int,
    }

    /// thread_throughput_qos_policy for per-thread throughput QoS.
    #[repr(C)]
    pub struct ThreadThroughputQosPolicy {
        pub thread_throughput_qos_tier: c_int,
    }

    /// task_suppression_policy for App Nap enforcement.
    /// COUNT = 9 (sizeof / sizeof(int)).
    #[repr(C)]
    pub struct TaskSuppressionPolicy {
        pub active: libc::c_int,
        pub lowpri_cpu: libc::c_int,
        pub timer_throttle: libc::c_int,
        pub disk_throttle: libc::c_int,
        pub cpu_limit: libc::c_int,
        pub suspend: libc::c_int,
        pub throughput_qos: libc::c_int,
        pub suppressed_cpu: libc::c_int,
        pub background_sockets: libc::c_int,
    }

    /// thread_time_constraint_policy for real-time UI thread scheduling.
    /// COUNT = 4 (4 × uint32_t).
    #[repr(C)]
    pub struct ThreadExtendedPolicy {
        pub timeshare: u32, // boolean_t
    }

    #[allow(dead_code)] // FFI layout; kernel fills these on get.
    pub struct ThreadTimeConstraintPolicy {
        pub period: u32,              // nanoseconds between periods
        pub computation: u32,         // nanoseconds of CPU per period
        pub constraint: u32,          // maximum scheduling delay (ns)
        pub preemptible: libc::c_int, // 0=non-preemptible, 1=preemptible
    }

    #[allow(clashing_extern_declarations)]
    extern "C" {
        pub fn mach_task_self() -> MachPortT;
        pub fn task_for_pid(target_tport: MachPortT, pid: pid_t, t: *mut MachPortT) -> KernReturnT;
        pub fn task_policy_set(
            task: MachPortT,
            flavor: TaskPolicyFlavorT,
            policy_info: *const c_void,
            count: MachMsgTypeNumberT,
        ) -> KernReturnT;
        pub fn task_policy_get(
            task: MachPortT,
            flavor: TaskPolicyFlavorT,
            policy_info: *mut c_void,
            count: *mut MachMsgTypeNumberT,
            get_default: *mut c_int,
        ) -> KernReturnT;
        pub fn proc_pidpath(pid: pid_t, buffer: *mut u8, buffersize: u32) -> c_int;
        pub fn mach_port_deallocate(target_task: MachPortT, name: MachPortT) -> KernReturnT;

        // Thread enumeration
        pub fn task_threads(
            task: MachPortT,
            thread_list: *mut *mut MachPortT,
            thread_count: *mut MachMsgTypeNumberT,
        ) -> KernReturnT;

        // Thread info
        pub fn thread_info(
            thread: MachPortT,
            flavor: u32,
            thread_info_out: *mut c_int,
            count: *mut MachMsgTypeNumberT,
        ) -> KernReturnT;

        // Per-thread policy
        pub fn thread_policy_set(
            thread: MachPortT,
            flavor: c_int,
            policy_info: *const c_void,
            count: MachMsgTypeNumberT,
        ) -> KernReturnT;
        pub fn thread_policy_get(
            thread: MachPortT,
            flavor: c_int,
            policy_info: *mut c_void,
            count: *mut MachMsgTypeNumberT,
            get_default: *mut c_int,
        ) -> KernReturnT;

        // VM deallocation for thread_list cleanup.
        // On macOS, mach_vm_deallocate uses mach_vm_address_t (u64) and
        // mach_vm_size_t (u64) but the target is mach_port_t (u32).
        pub fn vm_deallocate(target_task: MachPortT, address: usize, size: usize) -> KernReturnT;

        // Host + processor set enumeration (for batch task enumeration).

        pub fn host_processor_sets(
            host: MachPortT,
            pset_list: *mut *mut MachPortT,
            pset_count: *mut MachMsgTypeNumberT,
        ) -> KernReturnT;
        pub fn host_processor_set_priv(
            host_priv: MachPortT,
            set_name: MachPortT,
            pset: *mut MachPortT,
        ) -> KernReturnT;
        pub fn processor_set_tasks_with_flavor(
            pset: MachPortT,
            flavor: i32,
            task_list: *mut *mut MachPortT,
            task_count: *mut MachMsgTypeNumberT,
        ) -> KernReturnT;
        pub fn pid_for_task(task: MachPortT, pid: *mut i32) -> KernReturnT;

        // Mach port enumeration — returns all port names + types for a task.
        // Used for Mach port accounting: excessive port count = IPC leak.
        pub fn mach_port_names(
            target_task: MachPortT,
            names: *mut *mut MachPortT,
            names_cnt: *mut MachMsgTypeNumberT,
            types: *mut *mut MachMsgTypeNumberT,
            types_cnt: *mut MachMsgTypeNumberT,
        ) -> KernReturnT;
    }
}

// ── QoS / scheduling tier ────────────────────────────────────────────────────

/// The tier we want to enforce for a process in the Mach scheduler.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SchedulingTier {
    /// Interactive foreground — routed to P-Cores (Firestorm).
    Foreground,
    /// Normal background — scheduler decides core assignment.
    Normal,
    /// Throttled background — routed to E-Cores (Icestorm) + reduced I/O.
    Background,
}

/// Thread activity pattern detected within a process.
/// Used by decide_actions for differentiated scheduling decisions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThreadPattern {
    /// One thread consuming >80% CPU while most others are waiting.
    /// Possible infinite loop, regex backtracking, or spinlock.
    Runaway,
    /// All (or nearly all) threads are actively consuming CPU.
    /// Legitimate CPU-bound workload (compilation, rendering).
    Saturated,
    /// Most threads are waiting (I/O-bound / interactive behavior).
    /// Process is waiting on user input, network, or disk.
    IoBound,
    /// Mixed or not enough threads to classify.
    Normal,
}

/// Result of thread analysis within a process.
#[derive(Debug, Clone)]
pub struct ThreadAnalysis {
    /// Indices of hot threads (high CPU delta).
    pub hot: Vec<u64>,
    /// Indices of cold threads (waiting, low CPU).
    pub cold: Vec<u64>,
    /// Detected pattern.
    pub pattern: ThreadPattern,
    /// Total thread count.
    pub thread_count: usize,
    /// Number of threads actively running (not waiting).
    pub active_count: usize,
}

/// Per-thread QoS tier for big.LITTLE thread-level scheduling.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum ThreadTier {
    /// Hot thread → P-core routing (low latency, high throughput).
    Interactive,
    /// Utility thread → scheduler decides.
    Utility,
    /// Cold thread → E-core routing (background throughput).
    Background,
}

/// Latency QoS tier for direct Mach syscall (replaces `taskpolicy -l`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LatencyTier {
    /// Interactive: lowest latency, highest priority.
    Interactive,
    /// Default: scheduler decides.
    Default,
    /// Background: highest latency tolerance.
    Background,
}

/// Throughput QoS tier for direct Mach syscall (replaces `taskpolicy -t`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThroughputTier {
    /// High throughput (foreground, compilation).
    High,
    /// Default throughput.
    Default,
    /// Low throughput (background daemons).
    Low,
}

/// Result of applying a QoS policy change.
///
/// `success` reflects no-error outcomes including silent skips (cache-hit,
/// SIP-blocked, permanently-blocked) where NO syscall ran. `mutated` is true
/// only when `apply_task_policy` actually executed task_policy_set and got
/// KERN_SUCCESS. Use `mutated` for effect_decay enrollment to avoid phantom
/// observations.
#[derive(Debug, Clone)]
pub struct QoSOutcome {
    pub pid: u32,
    pub tier: SchedulingTier,
    pub success: bool,
    pub mutated: bool,
    pub error: Option<String>,
}

/// Mach stage that produced a fine-grained QoS diagnostic.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MachQoSStage {
    TaskForPid,
    ThreadEnumeration,
    ThreadLatencyPolicySet,
    ThreadThroughputPolicySet,
}

/// Stable interpretation of a non-zero Mach return code.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MachQoSFailureKind {
    /// The kernel denied authority to inspect or modify the target.
    Restricted,
    /// The request itself was invalid, including a stale thread index.
    InvalidRequest,
    /// The kernel could not provide a temporary resource for the operation.
    ResourceUnavailable,
    /// A non-authority kernel failure that must not be hidden as a restriction.
    KernelError,
}

/// Terminal state of one per-thread QoS attempt.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MachQoSTerminal {
    #[default]
    NotAttempted,
    PermanentlyBlocked,
    TaskAccessFailed,
    ThreadEnumerationFailed,
    ThreadListEmpty,
    ThreadIndexOutOfRange,
    /// The exact thread exists, but no verified original policies and durable
    /// per-thread restoration obligation exist before its first Mach write.
    UndoNotDurable,
    PolicySetCompleted,
    UnsupportedPlatform,
}

/// Exact return codes from each stage of a per-thread QoS operation.
///
/// `None` means the stage did not run. A recorded zero is materially
/// different: the stage ran and returned `KERN_SUCCESS`.
#[derive(Debug, Default, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MachQoSDiagnostics {
    pub task_for_pid: Option<i32>,
    pub thread_enumeration: Option<i32>,
    pub thread_latency_policy_set: Option<i32>,
    pub thread_throughput_policy_set: Option<i32>,
    pub terminal: MachQoSTerminal,
}

impl MachQoSDiagnostics {
    pub fn code_for(&self, stage: MachQoSStage) -> Option<i32> {
        match stage {
            MachQoSStage::TaskForPid => self.task_for_pid,
            MachQoSStage::ThreadEnumeration => self.thread_enumeration,
            MachQoSStage::ThreadLatencyPolicySet => self.thread_latency_policy_set,
            MachQoSStage::ThreadThroughputPolicySet => self.thread_throughput_policy_set,
        }
    }

    pub fn failed_stage(&self) -> Option<MachQoSStage> {
        [
            MachQoSStage::TaskForPid,
            MachQoSStage::ThreadEnumeration,
            MachQoSStage::ThreadLatencyPolicySet,
            MachQoSStage::ThreadThroughputPolicySet,
        ]
        .into_iter()
        .find(|stage| {
            self.code_for(*stage)
                .is_some_and(|code| code != mach_sys::KERN_SUCCESS)
        })
    }

    pub fn failure_kind(&self) -> Option<MachQoSFailureKind> {
        if self.terminal == MachQoSTerminal::PermanentlyBlocked {
            return Some(MachQoSFailureKind::Restricted);
        }
        if self.terminal == MachQoSTerminal::ThreadIndexOutOfRange {
            return Some(MachQoSFailureKind::InvalidRequest);
        }
        if self.terminal == MachQoSTerminal::ThreadListEmpty
            || self.terminal == MachQoSTerminal::UnsupportedPlatform
            || (self.terminal == MachQoSTerminal::TaskAccessFailed && self.failed_stage().is_none())
        {
            return Some(MachQoSFailureKind::ResourceUnavailable);
        }
        self.failed_stage().map(|stage| {
            classify_mach_failure(
                stage,
                self.code_for(stage)
                    .expect("failed stage always retains its exact return code"),
            )
        })
    }

    /// Stable, compact receipt for journals and decision-event detail.
    pub fn compact(&self) -> String {
        fn code(value: Option<i32>) -> String {
            value.map_or_else(|| "not-run".to_string(), |value| value.to_string())
        }
        format!(
            "task_for_pid={},task_threads={},thread_policy_set(latency={},throughput={}),terminal={:?},class={:?}",
            code(self.task_for_pid),
            code(self.thread_enumeration),
            code(self.thread_latency_policy_set),
            code(self.thread_throughput_policy_set),
            self.terminal,
            self.failure_kind()
        )
    }
}

/// Honest per-thread QoS receipt. `mutated` means at least one thread policy
/// reached `KERN_SUCCESS`; `partial` means exactly one of the two policies did.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ThreadQoSOutcome {
    pub mutated: bool,
    pub partial: bool,
    pub applied_policies: u8,
    #[serde(default)]
    pub native_readback_verified: bool,
    #[serde(default)]
    pub durable_undo_present: bool,
    pub diagnostics: MachQoSDiagnostics,
}

/// A native observation, not yet an actuator receipt or recovery authority.
/// XNU distinguishes an explicit policy from a default result; serializing a
/// default's current numeric tier cannot authorize restoring it as explicit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct NativeThreadPolicyValue {
    pub value: i32,
    pub is_default: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct NativeThreadPolicySnapshot {
    pub pid: u32,
    pub start_sec: u64,
    pub start_usec: u64,
    /// XNU thread_identifier_info.thread_id, never an enumeration position.
    pub thread_id: u64,
    pub latency: NativeThreadPolicyValue,
    pub throughput: NativeThreadPolicyValue,
    pub affinity: NativeThreadPolicyValue,
}

impl NativeThreadPolicySnapshot {
    pub fn belongs_to(&self, pid: u32, birth: (u64, u64), thread_id: u64) -> bool {
        pid != 0
            && self.pid == pid
            && birth.0 != 0
            && birth.1 < 1_000_000
            && (self.start_sec, self.start_usec) == birth
            && thread_id != 0
            && self.thread_id == thread_id
    }

    /// An implicit default cannot be reproduced by treating its current
    /// numeric policy as an explicit prior value. Remain fail-closed until a
    /// separately verified default-policy restore procedure exists.
    pub fn has_exact_explicit_prior(&self) -> bool {
        self.pid != 0
            && self.start_sec != 0
            && self.start_usec < 1_000_000
            && self.thread_id != 0
            && !self.latency.is_default
            && !self.throughput.is_default
            && !self.affinity.is_default
    }

    /// A read-only XNU observation MAY verify a requested QoS value. It does
    /// not prove that Apollo caused it, that the policy survived a horizon,
    /// that affinity was restored, or that any durable undo was persisted.
    pub fn matches_requested_qos(
        &self,
        pid: u32,
        birth: (u64, u64),
        thread_id: u64,
        tier: ThreadTier,
    ) -> bool {
        let (latency, throughput) = thread_qos_tier_values(tier);
        self.belongs_to(pid, birth, thread_id)
            && !self.latency.is_default
            && !self.throughput.is_default
            && self.latency.value == latency
            && self.throughput.value == throughput
    }
}

fn thread_qos_tier_values(tier: ThreadTier) -> (i32, i32) {
    use self::mach_sys::*;
    match tier {
        ThreadTier::Interactive => (LATENCY_QOS_TIER_0, THROUGHPUT_QOS_TIER_0),
        ThreadTier::Utility => (LATENCY_QOS_TIER_2, THROUGHPUT_QOS_TIER_2),
        ThreadTier::Background => (LATENCY_QOS_TIER_5, THROUGHPUT_QOS_TIER_5),
    }
}

#[cfg(target_os = "macos")]
unsafe fn native_thread_policy_read(
    port: ffi::MachPortT,
    flavor: i32,
) -> Option<NativeThreadPolicyValue> {
    let mut policy_value: i32 = 0;
    let mut count: ffi::MachMsgTypeNumberT = 1;
    let mut get_default: libc::c_int = 0;
    let status = ffi::thread_policy_get(
        port,
        flavor,
        (&mut policy_value as *mut i32).cast(),
        &mut count,
        &mut get_default,
    );
    (status == mach_sys::KERN_SUCCESS && count == 1 && (get_default == 0 || get_default == 1))
        .then_some(NativeThreadPolicyValue {
            value: policy_value,
            is_default: get_default != 0,
        })
}

/// The ThreadPolicyEffector's syscall success is not independent XNU readback
/// and cannot mean a lasting reversible treatment by itself.
fn thread_qos_policy_write_precondition(
    original_policies_captured: bool,
    per_thread_undo_durable: bool,
) -> bool {
    original_policies_captured && per_thread_undo_durable
}

/// THREAD_AFFINITY_POLICY is a *separate* kernel mutation from the latency
/// and throughput setters and requires its own original state and exact undo.
fn thread_affinity_write_precondition(
    original_affinity_captured: bool,
    affinity_undo_durable: bool,
) -> bool {
    original_affinity_captured && affinity_undo_durable
}

impl ThreadQoSOutcome {
    pub fn from_diagnostics(diagnostics: MachQoSDiagnostics) -> Self {
        let applied_policies = [
            diagnostics.thread_latency_policy_set,
            diagnostics.thread_throughput_policy_set,
        ]
        .into_iter()
        .flatten()
        .filter(|code| *code == mach_sys::KERN_SUCCESS)
        .count() as u8;
        Self {
            mutated: applied_policies > 0,
            partial: applied_policies == 1,
            applied_policies,
            native_readback_verified: false,
            durable_undo_present: false,
            diagnostics,
        }
    }

    /// Only separately verified per-thread XNU readback backed by a durable
    /// exact-thread undo may grant empirical Applied attribution.
    pub fn applied_credit_authorized(&self) -> bool {
        self.mutated
            && !self.partial
            && self.applied_policies == 2
            && self.diagnostics.terminal == MachQoSTerminal::PolicySetCompleted
            && self.native_readback_verified
            && self.durable_undo_present
    }

    pub fn failure_kind(&self) -> Option<MachQoSFailureKind> {
        self.diagnostics.failure_kind()
    }

    /// Compatibility rule for the historical boolean API: known policy
    /// blocks remain silent successful skips, while attempted failures remain
    /// false. New callers should consume `mutated` and `diagnostics` instead.
    pub fn legacy_success(&self) -> bool {
        self.mutated || self.diagnostics.terminal == MachQoSTerminal::PermanentlyBlocked
    }
}

fn classify_mach_failure(stage: MachQoSStage, code: i32) -> MachQoSFailureKind {
    match code {
        mach_sys::KERN_PROTECTION_FAILURE | mach_sys::KERN_NO_ACCESS => {
            MachQoSFailureKind::Restricted
        }
        // Darwin commonly collapses task_for_pid entitlement/hardened-runtime
        // denial into generic KERN_FAILURE. At later stages the same value is
        // not proof of an authority denial and remains a real kernel error.
        mach_sys::KERN_FAILURE if stage == MachQoSStage::TaskForPid => {
            MachQoSFailureKind::Restricted
        }
        mach_sys::KERN_INVALID_ARGUMENT => MachQoSFailureKind::InvalidRequest,
        mach_sys::KERN_NO_SPACE | mach_sys::KERN_RESOURCE_SHORTAGE => {
            MachQoSFailureKind::ResourceUnavailable
        }
        _ => MachQoSFailureKind::KernelError,
    }
}

fn kern_return_code(error: &str) -> Option<i32> {
    let rest = error.split("kern_return=").nth(1)?;
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        None
    } else {
        digits.parse().ok()
    }
}

/// Errno for a Mach receipt. A restriction stays `EPERM`. Any other kern
/// return stays 0 so it is not relabeled as a permission denial.
pub fn mach_error_errno(error: &str) -> i32 {
    let Some(code) = kern_return_code(error) else {
        return 0;
    };
    let stage = if error.contains("task_for_pid") {
        MachQoSStage::TaskForPid
    } else {
        MachQoSStage::ThreadLatencyPolicySet
    };
    match classify_mach_failure(stage, code) {
        MachQoSFailureKind::Restricted => libc::EPERM,
        MachQoSFailureKind::InvalidRequest
        | MachQoSFailureKind::ResourceUnavailable
        | MachQoSFailureKind::KernelError => 0,
    }
}

#[cfg(any(test, target_os = "macos"))]
fn find_thread(ports: &[u32], id: u64, identify: impl Fn(u32) -> Option<u64>) -> Option<u32> {
    if id == 0 {
        return None;
    }
    ports.iter().copied().find(|&p| identify(p) == Some(id))
}

#[cfg(target_os = "macos")]
fn kernel_thread_id(port: ffi::MachPortT) -> Option<u64> {
    // SDK thread_identifier_info_data_t: three uint64_t, count in natural_t units.
    let mut info = [0u64; 3];
    let mut count = 6;
    let kr = unsafe { ffi::thread_info(port, 4, info.as_mut_ptr().cast(), &mut count) };
    (kr == mach_sys::KERN_SUCCESS && count == 6 && info[0] != 0).then_some(info[0])
}

#[cfg(target_os = "macos")]
fn release_thread_list(thread_list: *mut ffi::MachPortT, thread_count: ffi::MachMsgTypeNumberT) {
    if thread_list.is_null() || thread_count == 0 {
        return;
    }
    unsafe {
        for index in 0..thread_count {
            ffi::mach_port_deallocate(ffi::mach_task_self(), *thread_list.add(index as usize));
        }
        let list_size = thread_count as usize * std::mem::size_of::<ffi::MachPortT>();
        ffi::vm_deallocate(ffi::mach_task_self(), thread_list as usize, list_size);
    }
}

/// Exact audit disposition for a tier request. The legacy `QoSOutcome`
/// intentionally masks protected and first-failure paths as successful skips;
/// direct actuator owners use this companion value for honest receipts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QoSAuditDisposition {
    Applied,
    NoOp,
    Blocked,
    Failed,
}

/// A short-lived send right to a process task port.
///
/// Acceleration leases keep this handle from elevation through rollback so
/// the undo path cannot be stranded by a second, independently denied
/// `task_for_pid` call. Dropping the handle always releases the send right.
#[derive(Debug)]
pub struct TaskPolicyLease {
    pid: u32,
    #[cfg(target_os = "macos")]
    port: ffi::MachPortT,
}

impl TaskPolicyLease {
    pub fn pid(&self) -> u32 {
        self.pid
    }
}

impl Drop for TaskPolicyLease {
    fn drop(&mut self) {
        #[cfg(target_os = "macos")]
        unsafe {
            if self.port != mach_sys::MACH_PORT_NULL {
                ffi::mach_port_deallocate(ffi::mach_task_self(), self.port);
                self.port = mach_sys::MACH_PORT_NULL;
            }
        }
    }
}

/// Snapshot of a single thread's state within a process.
#[derive(Debug, Clone)]
pub struct ThreadSnapshot {
    /// Native XNU thread_identifier_info.thread_id (not the enumeration index).
    pub thread_id: u64,
    /// Accumulated user-mode CPU time in microseconds.
    pub user_time_us: u64,
    /// Accumulated system-mode CPU time in microseconds.
    pub system_time_us: u64,
    /// CPU usage in kernel fixed-point (0–1000 per core).
    pub cpu_usage_raw: i32,
    /// Thread run state (TH_STATE_RUNNING=1, WAITING=3, etc.).
    pub run_state: i32,
}

// ── Manager ───────────────────────────────────────────────────────────────────

/// Staleness window for the `current_tier` cache. Within it a same-tier
/// request is a true no-op skip; past it Apollo re-applies to reconcile
/// with external mutations (app self-QoS, runningboard).
const CURRENT_TIER_TTL: std::time::Duration = std::time::Duration::from_secs(60);

type LastThreadQoSOutcome = (u64, u32, u64, ThreadTier, ThreadQoSOutcome);

type ScanStamp = (u64, (u64, u64)); // survey round and kernel process birth

pub struct MachQoSManager {
    /// Current tier per PID — we only issue a syscall when it changes.
    /// pid → (last tier Apollo applied, when). Fight-hunt fix (2026-06-10):
    /// the cache previously had no timestamps — a hit skipped the syscall
    /// FOREVER, but apps re-set their own QoS and runningboard re-stomps
    /// priorities on app state transitions, so Apollo's belief went stale
    /// and needed re-applies were silently skipped. Hits older than
    /// CURRENT_TIER_TTL now fall through to a real re-apply (~50µs, at
    /// most one per pid per TTL window).
    current_tier: HashMap<u32, (SchedulingTier, std::time::Instant, (u64, u64))>,
    /// PIDs permanently skipped (SIP, hardened runtime, or entitlement-protected).
    ///
    /// Unclassified blocks expire by TTL; proven task-access denials remain
    /// only while their full process identity still matches.
    permanently_blocked: HashSet<u32>,
    /// Insertion timestamps for `permanently_blocked`, used for TTL-based
    /// expiry alongside the liveness-based `gc_dead_pids`.
    permanently_blocked_since: HashMap<u32, std::time::Instant>,
    /// Proven task-port denials, bounded and invalidated by process identity.
    task_access_denied: HashMap<u32, crate::engine::process_identity::ProcessIdentity>,
    #[cfg(target_os = "macos")]
    task_access_exec_watch: Option<std::os::fd::OwnedFd>,
    /// Previous thread CPU times for delta tracking: (pid, thread_id) → total_cpu_us.
    prev_thread_cpu: HashMap<(u32, u64), (u64, Option<ScanStamp>)>,
    scan_round: u64,
    /// PIDs currently in App Nap suppression mode.
    app_napped: HashMap<u32, (u64, u64)>,
    /// Cached IO tier per PID — skip task_for_pid when tier unchanged.
    io_tier_cache: HashMap<u32, ((u64, u64), i32)>,
    /// Performance hint only. A hit requires fresh kernel readback before
    /// skipping a write, so PID reuse/external policy changes cannot lie.
    task_qos_hint: HashMap<u32, (i32, i32)>,
    /// Last synchronous per-thread receipt and its request identity. The
    /// identity prevents a concurrent caller from consuming another PID's
    /// diagnostic in the gap after the mediator releases the outer lock.
    last_thread_qos_outcome: std::sync::Mutex<Option<LastThreadQoSOutcome>>,
    thread_qos_generation: std::sync::atomic::AtomicU64,
}

impl MachQoSManager {
    pub fn new() -> Self {
        Self {
            current_tier: HashMap::new(),
            permanently_blocked: HashSet::new(),
            permanently_blocked_since: HashMap::new(),
            task_access_denied: HashMap::new(),
            #[cfg(target_os = "macos")]
            task_access_exec_watch: None,
            prev_thread_cpu: HashMap::new(),
            scan_round: 0,
            app_napped: HashMap::new(),
            io_tier_cache: HashMap::new(),
            task_qos_hint: HashMap::new(),
            last_thread_qos_outcome: std::sync::Mutex::new(None),
            thread_qos_generation: std::sync::atomic::AtomicU64::new(0),
        }
    }

    /// Acquire one task port for a bounded policy transaction. Callers that
    /// mutate through this handle must retain it until every owned policy has
    /// been restored.
    #[cfg(target_os = "macos")]
    pub fn acquire_task_policy_lease(&mut self, pid: u32) -> Option<TaskPolicyLease> {
        if self.permanently_blocked.contains(&pid) || Self::is_sip_protected(pid) {
            self.mark_blocked(pid);
            return None;
        }

        unsafe {
            let mut port = mach_sys::MACH_PORT_NULL;
            let kr = ffi::task_for_pid(ffi::mach_task_self(), pid as i32, &mut port);
            if kr != mach_sys::KERN_SUCCESS || port == mach_sys::MACH_PORT_NULL {
                self.mark_blocked(pid);
                return None;
            }
            Some(TaskPolicyLease { pid, port })
        }
    }

    #[cfg(not(target_os = "macos"))]
    pub fn acquire_task_policy_lease(&mut self, _pid: u32) -> Option<TaskPolicyLease> {
        None
    }

    /// Apply task latency and throughput policy through the same task port
    /// retained for rollback.
    pub fn set_latency_and_throughput_with_lease(
        &mut self,
        lease: &TaskPolicyLease,
        latency: LatencyTier,
        throughput: ThroughputTier,
    ) -> QoSOutcome {
        #[cfg(target_os = "macos")]
        {
            let latency_tier = match latency {
                LatencyTier::Interactive => mach_sys::LATENCY_QOS_TIER_0,
                LatencyTier::Default => mach_sys::LATENCY_QOS_TIER_UNSPECIFIED,
                LatencyTier::Background => mach_sys::LATENCY_QOS_TIER_5,
            };
            let throughput_tier = match throughput {
                ThroughputTier::High => mach_sys::THROUGHPUT_QOS_TIER_0,
                ThroughputTier::Default => mach_sys::THROUGHPUT_QOS_TIER_UNSPECIFIED,
                ThroughputTier::Low => mach_sys::THROUGHPUT_QOS_TIER_5,
            };
            let policy = ffi::TaskQosPolicy {
                task_latency_qos_tier: latency_tier,
                task_throughput_qos_tier: throughput_tier,
            };
            let result = self.set_task_qos_on_port(lease.pid, lease.port, &policy);
            QoSOutcome {
                pid: lease.pid,
                tier: SchedulingTier::Normal,
                success: result.is_ok(),
                mutated: matches!(result, Ok(true)),
                error: result
                    .err()
                    .map(|kr| format!("task_policy_set(QOS) via lease failed: kern_return={kr}")),
            }
        }

        #[cfg(not(target_os = "macos"))]
        QoSOutcome {
            pid: lease.pid,
            tier: SchedulingTier::Normal,
            success: false,
            mutated: false,
            error: Some("task policy leases are only available on macOS".into()),
        }
    }

    /// Independent native readback of the *same retained task port* used by a
    /// lease's rollback syscall. An in-memory QoS hint or a successful
    /// task_policy_set is never a verified restore. Unreadable kernel policy
    /// remains Unknown rather than inferred Default.
    pub fn task_qos_default_readback_with_lease(&self, lease: &TaskPolicyLease) -> Option<bool> {
        #[cfg(target_os = "macos")]
        {
            let mut policy = ffi::TaskQosPolicy {
                task_latency_qos_tier: 0,
                task_throughput_qos_tier: 0,
            };
            let mut count = mach_sys::TASK_QOS_POLICY_COUNT;
            let mut get_default = 0;
            let status = unsafe {
                ffi::task_policy_get(
                    lease.port,
                    mach_sys::TASK_POLICY_QOS,
                    &mut policy as *mut _ as *mut std::ffi::c_void,
                    &mut count,
                    &mut get_default,
                )
            };
            if status != mach_sys::KERN_SUCCESS || count != mach_sys::TASK_QOS_POLICY_COUNT {
                return None;
            }
            Some(
                get_default != 0
                    || (policy.task_latency_qos_tier == mach_sys::LATENCY_QOS_TIER_UNSPECIFIED
                        && policy.task_throughput_qos_tier
                            == mach_sys::THROUGHPUT_QOS_TIER_UNSPECIFIED),
            )
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = lease;
            None
        }
    }

    /// Read XNU's actual task-category policy for the exact PID+birth. A
    /// successful `task_policy_set`, cache hit, or a different non-normal
    /// category cannot prove the particular tier Apollo asked the kernel to
    /// apply. Retain Unknown on task-port/readback/identity failure.
    pub fn native_tier_matches_for_birth(
        pid: u32,
        birth: (u64, u64),
        expected: SchedulingTier,
    ) -> Option<bool> {
        #[cfg(target_os = "macos")]
        {
            if birth.0 == 0 || crate::engine::daemon_helpers::pid_start_time(pid) != birth {
                return None;
            }
            let mut port = mach_sys::MACH_PORT_NULL;
            if unsafe { ffi::task_for_pid(ffi::mach_task_self(), pid as i32, &mut port) }
                != mach_sys::KERN_SUCCESS
                || port == mach_sys::MACH_PORT_NULL
            {
                return None;
            }
            let mut policy = ffi::TaskCategoryPolicy { role: 0 };
            let mut count = mach_sys::TASK_CATEGORY_POLICY_COUNT;
            let mut get_default = 0;
            let status = unsafe {
                ffi::task_policy_get(
                    port,
                    mach_sys::TASK_CATEGORY_POLICY,
                    &mut policy as *mut _ as *mut std::ffi::c_void,
                    &mut count,
                    &mut get_default,
                )
            };
            unsafe {
                ffi::mach_port_deallocate(ffi::mach_task_self(), port);
            }
            if crate::engine::daemon_helpers::pid_start_time(pid) != birth
                || status != mach_sys::KERN_SUCCESS
                || count != mach_sys::TASK_CATEGORY_POLICY_COUNT
            {
                return None;
            }
            Some(Self::native_category_matches_tier(
                policy.role,
                get_default != 0,
                expected,
            ))
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (pid, birth, expected);
            None
        }
    }

    /// Backward-compatible readback contract for existing EffectLedger undo.
    pub fn native_tier_is_normal_for_birth(pid: u32, birth: (u64, u64)) -> Option<bool> {
        Self::native_tier_matches_for_birth(pid, birth, SchedulingTier::Normal)
    }

    /// Independent XNU readback of TASK_SUPPRESSION_POLICY for one exact
    /// PID+nacimiento. An accepted task_policy_set or an App Nap userspace
    /// cache entry cannot prove that a suppression was applied or removed.
    pub fn native_app_nap_matches_for_birth(
        pid: u32,
        birth: (u64, u64),
        suppressed: bool,
    ) -> Option<bool> {
        #[cfg(target_os = "macos")]
        {
            if birth.0 == 0 || crate::engine::daemon_helpers::pid_start_time(pid) != birth {
                return None;
            }
            let mut port = mach_sys::MACH_PORT_NULL;
            if unsafe { ffi::task_for_pid(ffi::mach_task_self(), pid as i32, &mut port) }
                != mach_sys::KERN_SUCCESS
                || port == mach_sys::MACH_PORT_NULL
            {
                return None;
            }
            let mut policy: ffi::TaskSuppressionPolicy = unsafe { std::mem::zeroed() };
            let mut count = mach_sys::TASK_SUPPRESSION_POLICY_COUNT;
            let mut get_default = 0;
            let status = unsafe {
                ffi::task_policy_get(
                    port,
                    mach_sys::TASK_SUPPRESSION_POLICY,
                    &mut policy as *mut _ as *mut std::ffi::c_void,
                    &mut count,
                    &mut get_default,
                )
            };
            unsafe { ffi::mach_port_deallocate(ffi::mach_task_self(), port) };
            if crate::engine::daemon_helpers::pid_start_time(pid) != birth
                || status != mach_sys::KERN_SUCCESS
                || count != mach_sys::TASK_SUPPRESSION_POLICY_COUNT
            {
                return None;
            }
            Some(Self::native_app_nap_policy_matches(
                &policy,
                get_default != 0,
                suppressed,
            ))
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (pid, birth, suppressed);
            None
        }
    }

    #[cfg(target_os = "macos")]
    fn native_app_nap_policy_matches(
        policy: &ffi::TaskSuppressionPolicy,
        get_default: bool,
        suppressed: bool,
    ) -> bool {
        if suppressed {
            !get_default
                && policy.active == 1
                && policy.lowpri_cpu == 1
                && policy.timer_throttle == mach_sys::LATENCY_QOS_TIER_5
                && policy.disk_throttle == 1
                && policy.cpu_limit == 0
                && policy.suspend == 0
                && policy.throughput_qos == mach_sys::THROUGHPUT_QOS_TIER_5
                && policy.suppressed_cpu == 1
                && policy.background_sockets == 1
        } else {
            get_default
                || (policy.active == 0
                    && policy.lowpri_cpu == 0
                    && policy.timer_throttle == mach_sys::LATENCY_QOS_TIER_UNSPECIFIED
                    && policy.disk_throttle == 0
                    && policy.cpu_limit == 0
                    && policy.suspend == 0
                    && policy.throughput_qos == mach_sys::THROUGHPUT_QOS_TIER_UNSPECIFIED
                    && policy.suppressed_cpu == 0
                    && policy.background_sockets == 0)
        }
    }

    /// Interpret an actual task_policy_get category, never a process-class
    /// heuristic or a cached tier. A third category (e.g. graphics server)
    /// must NOT be mistaken for the requested Background category.
    fn native_category_matches_tier(
        role: i32,
        get_default: bool,
        expected: SchedulingTier,
    ) -> bool {
        let actual = if get_default {
            mach_sys::TASK_UNSPECIFIED
        } else {
            role
        };
        actual
            == match expected {
                SchedulingTier::Foreground => mach_sys::TASK_FOREGROUND_APPLICATION,
                SchedulingTier::Normal => mach_sys::TASK_UNSPECIFIED,
                SchedulingTier::Background => mach_sys::TASK_BACKGROUND_APPLICATION,
            }
    }

    /// Read actual latency/throughput QoS on a fresh same-birth task handle,
    /// not a TaskQoS userspace hint. Unreadable native policy is Unknown.
    pub fn native_task_qos_is_default_for_birth(pid: u32, birth: (u64, u64)) -> Option<bool> {
        #[cfg(target_os = "macos")]
        {
            if birth.0 == 0 || crate::engine::daemon_helpers::pid_start_time(pid) != birth {
                return None;
            }
            let mut port = mach_sys::MACH_PORT_NULL;
            if unsafe { ffi::task_for_pid(ffi::mach_task_self(), pid as i32, &mut port) }
                != mach_sys::KERN_SUCCESS
                || port == mach_sys::MACH_PORT_NULL
            {
                return None;
            }
            let mut policy = ffi::TaskQosPolicy {
                task_latency_qos_tier: 0,
                task_throughput_qos_tier: 0,
            };
            let mut count = mach_sys::TASK_QOS_POLICY_COUNT;
            let mut get_default = 0;
            let status = unsafe {
                ffi::task_policy_get(
                    port,
                    mach_sys::TASK_POLICY_QOS,
                    &mut policy as *mut _ as *mut std::ffi::c_void,
                    &mut count,
                    &mut get_default,
                )
            };
            unsafe {
                ffi::mach_port_deallocate(ffi::mach_task_self(), port);
            }
            if crate::engine::daemon_helpers::pid_start_time(pid) != birth
                || status != mach_sys::KERN_SUCCESS
                || count != mach_sys::TASK_QOS_POLICY_COUNT
            {
                return None;
            }
            Some(
                get_default != 0
                    || (policy.task_latency_qos_tier == mach_sys::LATENCY_QOS_TIER_UNSPECIFIED
                        && policy.task_throughput_qos_tier
                            == mach_sys::THROUGHPUT_QOS_TIER_UNSPECIFIED),
            )
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (pid, birth);
            None
        }
    }

    /// Record `pid` as permanently blocked, stamping insertion time for
    /// TTL-based GC (A7).
    #[inline]
    pub(crate) fn mark_blocked(&mut self, pid: u32) {
        if self.permanently_blocked.insert(pid) {
            self.permanently_blocked_since
                .insert(pid, std::time::Instant::now());
        }
    }

    pub fn is_permanently_blocked(&self, pid: u32) -> bool {
        self.permanently_blocked.contains(&pid)
    }

    fn remember_task_access_denial(
        &mut self,
        identity: crate::engine::process_identity::ProcessIdentity,
        error: &str,
    ) {
        self.drain_task_exec_events();
        if identity.start_sec != 0
            && !identity.name.is_empty()
            && self.task_access_denied.len() < 512
            && error.contains("task_for_pid")
            && mach_error_errno(error) == libc::EPERM
            && self.watch_task_exec(identity.pid)
        {
            self.store_task_access_denial(identity, error);
        }
    }

    fn store_task_access_denial(
        &mut self,
        identity: crate::engine::process_identity::ProcessIdentity,
        error: &str,
    ) {
        if identity.start_sec == 0
            || identity.name.is_empty()
            || !error.contains("task_for_pid")
            || mach_error_errno(error) != libc::EPERM
            || (self.task_access_denied.len() >= 512
                && !self.task_access_denied.contains_key(&identity.pid))
        {
            return;
        }
        // Do not leak an identity-bound restriction into PID-only consumers.
        self.permanently_blocked.remove(&identity.pid);
        self.permanently_blocked_since.remove(&identity.pid);
        self.task_access_denied.insert(identity.pid, identity);
    }

    #[cfg(target_os = "macos")]
    fn watch_task_exec(&mut self, pid: u32) -> bool {
        use std::os::fd::{AsRawFd, FromRawFd};
        if self.task_access_exec_watch.is_none() {
            let fd = unsafe { libc::kqueue() };
            if fd < 0 {
                return false;
            }
            let fd = unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) };
            if unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
                return false;
            }
            self.task_access_exec_watch = Some(fd);
        }
        let mut change: libc::kevent = unsafe { std::mem::zeroed() };
        change.ident = pid as _;
        change.filter = libc::EVFILT_PROC;
        change.flags = libc::EV_ADD | libc::EV_ONESHOT;
        change.fflags = libc::NOTE_EXEC | libc::NOTE_EXIT;
        // Registration failure falls back to the existing short TTL block.
        unsafe {
            libc::kevent(
                self.task_access_exec_watch.as_ref().unwrap().as_raw_fd(),
                &change,
                1,
                std::ptr::null_mut(),
                0,
                std::ptr::null(),
            ) == 0
        }
    }

    #[cfg(not(target_os = "macos"))]
    fn watch_task_exec(&mut self, _pid: u32) -> bool {
        false
    }

    #[cfg(target_os = "macos")]
    fn drain_task_exec_events(&mut self) {
        use std::os::fd::AsRawFd;
        let Some(watch) = &self.task_access_exec_watch else {
            return;
        };
        let fd = watch.as_raw_fd();
        let timeout = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // At most 512 watched identities, no thread and no blocking wait.
        for _ in 0..8 {
            let mut events: [libc::kevent; 64] = unsafe { std::mem::zeroed() };
            let count =
                unsafe { libc::kevent(fd, std::ptr::null(), 0, events.as_mut_ptr(), 64, &timeout) };
            if count < 0 {
                if std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
                    self.task_access_denied.clear();
                    self.task_access_exec_watch = None;
                }
                break;
            }
            for event in &events[..count as usize] {
                self.restriction_matches(event.ident as u32, None);
            }
            if count < 64 {
                break;
            }
        }
    }

    #[cfg(not(target_os = "macos"))]
    fn drain_task_exec_events(&mut self) {}

    fn restriction_matches(
        &mut self,
        pid: u32,
        current: Option<&crate::engine::process_identity::ProcessIdentity>,
    ) -> bool {
        let Some(stored) = self.task_access_denied.get(&pid) else {
            return false;
        };
        if current.is_some_and(|current| {
            current.pid == stored.pid
                && current.start_sec == stored.start_sec
                && current.start_usec == stored.start_usec
                && current.name == stored.name
        }) {
            return true;
        }
        self.task_access_denied.remove(&pid);
        #[cfg(target_os = "macos")]
        if let Some(watch) = &self.task_access_exec_watch {
            use std::os::fd::AsRawFd;
            let mut change: libc::kevent = unsafe { std::mem::zeroed() };
            change.ident = pid as _;
            change.filter = libc::EVFILT_PROC;
            change.flags = libc::EV_DELETE;
            unsafe {
                libc::kevent(
                    watch.as_raw_fd(),
                    &change,
                    1,
                    std::ptr::null_mut(),
                    0,
                    std::ptr::null(),
                );
            }
        }
        self.permanently_blocked.remove(&pid);
        self.permanently_blocked_since.remove(&pid);
        self.current_tier.remove(&pid);
        self.io_tier_cache.remove(&pid);
        self.task_qos_hint.remove(&pid);
        false
    }

    pub fn task_access_restricted(&mut self, pid: u32) -> bool {
        self.drain_task_exec_events();
        if !self.task_access_denied.contains_key(&pid) {
            return false;
        }
        let current = crate::engine::process_identity::ProcessIdentity::from_pid(pid);
        self.restriction_matches(pid, current.as_ref())
    }

    /// Apply `tier` to `pid`.  Skips the syscall if already at that tier
    /// or if the PID is permanently blocked.
    pub fn set_tier(&mut self, pid: u32, tier: SchedulingTier) -> QoSOutcome {
        let (mut outcome, disposition) = self.set_tier_audited(pid, tier);
        if disposition == QoSAuditDisposition::Failed {
            // Preserve the historical public contract: task-policy failures
            // become permanently blocked silent skips for legacy callers.
            outcome.success = true;
            outcome.mutated = false;
            outcome.error = None;
        }
        outcome
    }

    /// Apply `tier` while retaining the exact distinction between cache no-op,
    /// policy block, successful mutation, and syscall failure.
    pub fn set_tier_audited(
        &mut self,
        pid: u32,
        tier: SchedulingTier,
    ) -> (QoSOutcome, QoSAuditDisposition) {
        self.set_tier_audited_if(pid, tier, || true)
    }

    /// Audited tier application with a revocable callback checked immediately
    /// before `task_policy_set`. Denial is reported as `Blocked` and does not
    /// change the tier cache.
    pub fn set_tier_audited_if(
        &mut self,
        pid: u32,
        tier: SchedulingTier,
        authorized: impl FnMut() -> bool,
    ) -> (QoSOutcome, QoSAuditDisposition) {
        self.set_tier_audited_with_cache_policy(pid, tier, authorized, true)
    }

    /// Physical undo is not a performance cache hit. The short-lived tier
    /// cache is not an XNU readback, and an external writer can invalidate it.
    /// Recovery uses the SAME process-birth and authorization callback but
    /// must traverse the native task_policy_set path, even if the cached tier
    /// already says Normal. This grants no new action or credential.
    pub fn restore_tier_audited_if(
        &mut self,
        pid: u32,
        tier: SchedulingTier,
        authorized: impl FnMut() -> bool,
    ) -> (QoSOutcome, QoSAuditDisposition) {
        self.set_tier_audited_with_cache_policy(pid, tier, authorized, false)
    }

    fn set_tier_audited_with_cache_policy(
        &mut self,
        pid: u32,
        tier: SchedulingTier,
        mut authorized: impl FnMut() -> bool,
        allow_cached_noop: bool,
    ) -> (QoSOutcome, QoSAuditDisposition) {
        use crate::engine::daemon_helpers::pid_start_time;
        let birth = pid_start_time(pid);
        let mut authorized = || authorized() && pid_start_time(pid) == birth;
        // Permanently blocked PIDs (SIP-protected) — never retry.
        if birth.0 == 0
            || self.task_access_restricted(pid)
            || self.permanently_blocked.contains(&pid)
        {
            return (
                QoSOutcome {
                    pid,
                    tier,
                    success: true,
                    mutated: false,
                    error: None,
                },
                QoSAuditDisposition::Blocked,
            );
        }

        // Check cache FIRST: any pid already in current_tier has been
        // successfully task_for_pid'd before, so by construction it is not
        // SIP-protected. Short-circuiting here skips the proc_pidpath()
        // syscall that is_sip_protected() would otherwise cost on every
        // single set_tier call — which matters on the unfreeze hot path
        // where we promote every pid to Foreground. Steady state drops
        // from 2 syscalls per set_tier (proc_pidpath + task_policy) to 1.
        //
        // [Hennessy & Patterson 2017] §2.1 — "make the common case fast";
        // the common case during unfreeze is a pid already classified.
        if let Some(&(cached, stamped_at, _)) =
            self.current_tier.get(&pid).filter(|entry| entry.2 == birth)
        {
            if allow_cached_noop && cached == tier && stamped_at.elapsed() < CURRENT_TIER_TTL {
                return (
                    QoSOutcome {
                        pid,
                        tier,
                        success: true,
                        mutated: false,
                        error: None,
                    },
                    QoSAuditDisposition::NoOp,
                );
            }
            // Same tier but stale stamp: fall through to a real re-apply —
            // external writers may have changed the live policy underneath us.
            // Cached with a different tier — skip is_sip_protected (already
            // proven non-SIP) and go straight to apply_task_policy below.
            let identity = crate::engine::process_identity::ProcessIdentity::from_pid(pid);
            let (result, authority_denied) = self.apply_task_policy_if(pid, tier, &mut authorized);
            if authority_denied {
                return (result, QoSAuditDisposition::Blocked);
            }
            if result.success {
                self.current_tier
                    .insert(pid, (tier, std::time::Instant::now(), birth));
                let disposition = if result.mutated {
                    QoSAuditDisposition::Applied
                } else {
                    QoSAuditDisposition::NoOp
                };
                return (result, disposition);
            } else {
                self.mark_blocked(pid);
                if let (Some(identity), Some(error)) = (identity, result.error.as_deref()) {
                    self.remember_task_access_denial(identity, error);
                }
                self.current_tier.remove(&pid);
                return (result, QoSAuditDisposition::Failed);
            }
        }

        // First encounter with this pid — pay the SIP classification cost.
        // Pre-filter: if the executable is in a SIP-protected path or
        // proc_pidpath fails, block permanently without attempting task_for_pid.
        if Self::is_sip_protected(pid) {
            self.mark_blocked(pid);
            return (
                QoSOutcome {
                    pid,
                    tier,
                    success: true,
                    mutated: false,
                    error: None,
                },
                QoSAuditDisposition::Blocked,
            );
        }

        let identity = crate::engine::process_identity::ProcessIdentity::from_pid(pid);
        let (result, authority_denied) = self.apply_task_policy_if(pid, tier, &mut authorized);
        if authority_denied {
            return (result, QoSAuditDisposition::Blocked);
        }

        if result.success {
            self.current_tier
                .insert(pid, (tier, std::time::Instant::now(), birth));
            let disposition = if result.mutated {
                QoSAuditDisposition::Applied
            } else {
                QoSAuditDisposition::NoOp
            };
            (result, disposition)
        } else {
            // task_for_pid failed — block permanently, but retain the exact
            // failure for audited direct-actuator callers.
            self.mark_blocked(pid);
            if let (Some(identity), Some(error)) = (identity, result.error.as_deref()) {
                self.remember_task_access_denial(identity, error);
            }
            self.current_tier.remove(&pid);
            (result, QoSAuditDisposition::Failed)
        }
    }

    /// Purge dead PIDs from all tracking maps.
    /// Call periodically (e.g. every 30 cycles) to prevent unbounded growth
    /// and to handle PID recycling — a recycled PID must be re-evaluated.
    ///
    /// Keep proven task-access denials only for the same live identity.
    /// Generic blocks still expire after 60 seconds so transient failures
    /// do not become permanent capability verdicts.
    pub fn gc_dead_pids(&mut self) {
        const PERM_BLOCK_TTL: std::time::Duration = std::time::Duration::from_secs(60);
        let now = std::time::Instant::now();
        let denied: Vec<_> = self.task_access_denied.keys().copied().collect();
        self.drain_task_exec_events();
        for pid in denied {
            let current = crate::engine::process_identity::ProcessIdentity::from_pid(pid);
            self.restriction_matches(pid, current.as_ref());
        }
        let blocked_since = &self.permanently_blocked_since;
        self.permanently_blocked.retain(|&pid| {
            let alive = (unsafe { libc::kill(pid as i32, 0) }) == 0;
            if !alive {
                return false;
            }
            // Alive: keep only if the block was recorded recently.  Expired
            // entries are re-evaluated next set_tier call (which will re-add
            // them via mark_blocked on subsequent failure).
            match blocked_since.get(&pid) {
                Some(t) => now.duration_since(*t) < PERM_BLOCK_TTL,
                // Unknown insertion time (upgrade from older state) — drop
                // so it gets re-stamped if it really is still blocked.
                None => false,
            }
        });
        self.permanently_blocked_since
            .retain(|&pid, _| self.permanently_blocked.contains(&pid));
        self.current_tier
            .retain(|&pid, entry| crate::engine::daemon_helpers::pid_start_time(pid) == entry.2);
        self.prev_thread_cpu
            .retain(|&(pid, _), _| (unsafe { libc::kill(pid as i32, 0) }) == 0);
        self.app_napped
            .retain(|&pid, birth| crate::engine::daemon_helpers::pid_start_time(pid) == *birth);
        self.io_tier_cache.retain(|&pid, (birth, _)| {
            crate::engine::daemon_helpers::pid_start_time(pid) == *birth
        });
    }

    /// Apply QoS changes to many processes in one pass.
    pub fn apply_batch(&mut self, changes: &[(u32, SchedulingTier)]) -> Vec<QoSOutcome> {
        changes
            .iter()
            .map(|(pid, tier)| self.set_tier(*pid, *tier))
            .collect()
    }

    /// Remove tracking for a PID (process has exited).
    pub fn remove(&mut self, pid: u32) {
        self.current_tier.remove(&pid);
    }

    /// Forget a completed lease's tier cache only for its original process
    /// incarnation. A recycled numeric PID may already be owned by another
    /// producer; deleting its new cached tier would erase that producer's
    /// reconciliation visibility. This cache check never certifies kernel
    /// rollback (the durable EffectLedger has a separate birth-aware fence).
    pub fn remove_if_birth(&mut self, pid: u32, birth: (u64, u64)) -> bool {
        if birth.0 == 0 || birth.1 >= 1_000_000 {
            return false;
        }
        if self
            .current_tier
            .get(&pid)
            .is_some_and(|(_, _, cached_birth)| *cached_birth == birth)
        {
            self.current_tier.remove(&pid);
            true
        } else {
            false
        }
    }

    /// Current tier for a PID, or None if not tracked.
    pub fn current_tier(&self, pid: u32) -> Option<SchedulingTier> {
        self.current_tier.get(&pid).and_then(|(tier, _, birth)| {
            (crate::engine::daemon_helpers::pid_start_time(pid) == *birth).then_some(*tier)
        })
    }

    /// Return all currently tracked (pid, tier) pairs.
    pub fn current_tier_keys(&self) -> Vec<(u32, SchedulingTier)> {
        self.current_tier
            .iter()
            .filter_map(|(&pid, (tier, _, birth))| {
                (crate::engine::daemon_helpers::pid_start_time(pid) == *birth)
                    .then_some((pid, *tier))
            })
            .collect()
    }

    /// All PIDs currently App-Napped by Apollo. Fight-hunt fix
    /// (2026-06-10): the release sweep previously iterated
    /// `current_tier_keys()` and filtered by nap state — but `app_napped`
    /// is an independent set; a napped pid with no tier entry was
    /// invisible to the sweep and stayed throttled forever.
    pub fn app_napped_pids(&self) -> Vec<u32> {
        self.app_napped.keys().copied().collect()
    }

    /// Count of processes currently pushed to E-Cores.
    pub fn background_count(&self) -> usize {
        self.current_tier
            .values()
            .filter(|(t, _, _)| *t == SchedulingTier::Background)
            .count()
    }

    // ── Phase 1: Thread-level scheduling ────────────────────────────────

    /// Enumerate all threads in a process and return their CPU/state snapshots.
    /// Returns `None` if the process is SIP-protected or task_for_pid fails.
    pub fn enumerate_threads(&self, pid: u32) -> Option<Vec<ThreadSnapshot>> {
        if !self.thread_probe_permitted(pid) {
            return None;
        }
        Self::enumerate_threads_unlocked(pid)
    }

    /// The caller must check this under the shared manager lock both before
    /// and after an unlocked Mach probe. This is a guard, not authorization
    /// to mutate a process's scheduling policy.
    pub(crate) fn thread_probe_permitted(&self, pid: u32) -> bool {
        !self.permanently_blocked.contains(&pid)
    }

    /// Kernel-only thread snapshot. The decision stage uses this outside the
    /// shared QoS mutex, then rechecks the guard before mutating CPU history.
    #[cfg(target_os = "macos")]
    pub(crate) fn enumerate_threads_unlocked(pid: u32) -> Option<Vec<ThreadSnapshot>> {
        unsafe {
            use self::ffi::*;
            use self::mach_sys::*;

            let mut task_port: MachPortT = MACH_PORT_NULL;
            let kr = task_for_pid(mach_task_self(), pid as i32, &mut task_port);
            if kr != KERN_SUCCESS {
                return None;
            }

            let mut thread_list: *mut MachPortT = std::ptr::null_mut();
            let mut thread_count: MachMsgTypeNumberT = 0;

            let kr = task_threads(task_port, &mut thread_list, &mut thread_count);
            // Release task port early — thread ports are independent.
            mach_port_deallocate(mach_task_self(), task_port);

            if kr != KERN_SUCCESS || thread_list.is_null() || thread_count == 0 {
                return None;
            }

            let mut snapshots = Vec::with_capacity(thread_count as usize);

            for i in 0..thread_count {
                let thread_port = *thread_list.add(i as usize);
                let mut info = std::mem::zeroed::<ThreadBasicInfo>();
                let mut count = THREAD_BASIC_INFO_COUNT;

                let kr = thread_info(
                    thread_port,
                    THREAD_BASIC_INFO,
                    &mut info as *mut ThreadBasicInfo as *mut i32,
                    &mut count,
                );

                if let Some(thread_id) = (kr == KERN_SUCCESS)
                    .then(|| kernel_thread_id(thread_port))
                    .flatten()
                {
                    let user_us = info.user_time_seconds as u64 * 1_000_000
                        + info.user_time_microseconds as u64;
                    let sys_us = info.system_time_seconds as u64 * 1_000_000
                        + info.system_time_microseconds as u64;

                    snapshots.push(ThreadSnapshot {
                        thread_id,
                        user_time_us: user_us,
                        system_time_us: sys_us,
                        cpu_usage_raw: info.cpu_usage,
                        run_state: info.run_state,
                    });
                }

                // Release thread port to avoid Mach port leaks.
                mach_port_deallocate(mach_task_self(), thread_port);
            }

            // Deallocate the thread list array allocated by task_threads.
            let list_size = (thread_count as u64) * (std::mem::size_of::<MachPortT>() as u64);
            vm_deallocate(mach_task_self(), thread_list as usize, list_size as usize);

            Some(snapshots)
        }
    }

    #[cfg(not(target_os = "macos"))]
    pub(crate) fn enumerate_threads_unlocked(_pid: u32) -> Option<Vec<ThreadSnapshot>> {
        None
    }

    /// Classify threads as hot or cold based on CPU delta tracking.
    ///
    /// A thread is "hot" if its CPU delta (since last enumeration) exceeds
    /// 5% of wall-clock time. A thread is "cold" if it spent >90% in
    /// TH_STATE_WAITING.
    ///
    /// Returns `(hot_indices, cold_indices)`.
    pub fn classify_threads(
        &mut self,
        pid: u32,
        threads: &[ThreadSnapshot],
    ) -> (Vec<u64>, Vec<u64>) {
        let analysis = self.analyze_threads(pid, threads);
        (analysis.hot, analysis.cold)
    }

    /// Full thread analysis: hot/cold classification + pattern detection.
    ///
    /// Pattern detection (based on thread state distribution):
    /// - Runaway: 1 thread >80% CPU raw while >75% of threads are WAITING
    /// - Saturated: >75% of threads are hot (legitimate CPU-bound workload)
    /// - IoBound: >80% of threads are cold/waiting
    /// - Normal: mixed or insufficient data
    pub fn analyze_threads(&mut self, pid: u32, threads: &[ThreadSnapshot]) -> ThreadAnalysis {
        self.analyze_scoped_threads(pid, threads, None)
    }

    pub(crate) fn begin_thread_scan(&mut self) -> u64 {
        self.scan_round = self.scan_round.checked_add(1).unwrap_or_else(|| {
            self.prev_thread_cpu.clear();
            1
        });
        // Stable kernel IDs, unlike array offsets, do not recycle at each sample.
        // Drop churn from long-lived processes in a single amortized sweep.
        if self.scan_round % 16 == 0 {
            let previous = self.scan_round - 1;
            self.prev_thread_cpu
                .retain(|_, (_, stamp)| stamp.is_some_and(|(r, _)| r >= previous));
        }
        self.scan_round
    }

    pub(crate) fn analyze_scoped_threads(
        &mut self,
        pid: u32,
        threads: &[ThreadSnapshot],
        stamp: Option<ScanStamp>,
    ) -> ThreadAnalysis {
        let previous_stamp = stamp.map(|(round, birth)| (round.saturating_sub(1), birth));
        let mut hot = Vec::new();
        let mut cold = Vec::new();
        let mut active_count = 0usize;

        for t in threads {
            let key = (pid, t.thread_id);
            let total_cpu = t.user_time_us + t.system_time_us;

            let is_waiting = t.run_state == mach_sys::TH_STATE_WAITING;
            if !is_waiting {
                active_count += 1;
            }

            if let Some((prev_cpu, _)) = self
                .prev_thread_cpu
                .insert(key, (total_cpu, stamp))
                .filter(|(_, previous)| *previous == previous_stamp)
            {
                let delta = total_cpu.saturating_sub(prev_cpu);
                // Hot: >50ms of CPU in the last cycle (roughly 5% of a 1s cycle).
                if delta > 50_000 || t.cpu_usage_raw > 50 {
                    hot.push(t.thread_id);
                } else if is_waiting && t.cpu_usage_raw < 5 {
                    cold.push(t.thread_id);
                }
            }
        }

        let n = threads.len();
        let pattern = if n < 2 {
            ThreadPattern::Normal
        } else {
            // Runaway: exactly 1 very hot thread + most others waiting.
            let very_hot = threads.iter().filter(|t| t.cpu_usage_raw > 800).count();
            let waiting = threads
                .iter()
                .filter(|t| t.run_state == mach_sys::TH_STATE_WAITING)
                .count();

            if very_hot == 1 && waiting * 4 >= n * 3 {
                // 1 thread at >80% CPU, ≥75% threads waiting → runaway
                ThreadPattern::Runaway
            } else if hot.len() * 4 >= n * 3 {
                // ≥75% threads are hot → CPU-bound saturation
                ThreadPattern::Saturated
            } else if cold.len() * 5 >= n * 4 {
                // ≥80% threads are cold → I/O-bound
                ThreadPattern::IoBound
            } else {
                ThreadPattern::Normal
            }
        };

        ThreadAnalysis {
            hot,
            cold,
            pattern,
            thread_count: n,
            active_count,
        }
    }

    /// Apply a per-thread QoS tier while preserving the historical boolean
    /// contract used by `ThreadPolicyEffector`.
    pub fn set_thread_qos(&self, pid: u32, thread_id: u64, tier: ThreadTier) -> bool {
        self.set_thread_qos_audited(pid, thread_id, tier)
            .legacy_success()
    }

    /// Apply per-thread QoS and retain the exact Mach result from every stage.
    ///
    /// No thread operation is attempted unless `task_for_pid` returned a
    /// non-null task port. This is intentionally not a privilege bypass: when
    /// task access is restricted, callers receive an honest restriction and
    /// may choose a non-Mach fallback such as a reversible nice adjustment.
    pub fn set_thread_qos_audited(
        &self,
        pid: u32,
        thread_id: u64,
        tier: ThreadTier,
    ) -> ThreadQoSOutcome {
        self.set_thread_qos_for_birth(
            pid,
            thread_id,
            tier,
            crate::engine::daemon_helpers::pid_start_time(pid),
        )
    }

    pub(crate) fn set_thread_qos_for_birth(
        &self,
        pid: u32,
        thread_id: u64,
        tier: ThreadTier,
        birth: (u64, u64),
    ) -> ThreadQoSOutcome {
        let mut outcome = self.apply_thread_qos_audited(pid, thread_id, tier, birth);
        if outcome.mutated && !outcome.partial {
            // Must be a SECOND native task/threads enumeration after the
            // syscall, not the return code or cached policy diagnosis.
            // It grants only readback, never durable undo or causal credit.
            outcome.native_readback_verified = Self::native_thread_policy_snapshot_for_birth(
                pid, thread_id, birth,
            )
            .is_some_and(|observed| observed.matches_requested_qos(pid, birth, thread_id, tier));
        }
        let generation = self
            .thread_qos_generation
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            .wrapping_add(1);
        *self
            .last_thread_qos_outcome
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) =
            Some((generation, pid, thread_id, tier, outcome.clone()));
        outcome
    }

    pub fn thread_qos_generation(&self) -> u64 {
        self.thread_qos_generation
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Return the last receipt only when it belongs to this exact request.
    /// A mismatch fails closed instead of attributing another worker's result.
    pub fn thread_qos_outcome_for(
        &self,
        generation: u64,
        pid: u32,
        thread_id: u64,
        tier: ThreadTier,
    ) -> Option<ThreadQoSOutcome> {
        self.last_thread_qos_outcome
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_ref()
            .filter(
                |(stored_generation, stored_pid, stored_idx, stored_tier, _)| {
                    *stored_generation == generation
                        && *stored_pid == pid
                        && *stored_idx == thread_id
                        && *stored_tier == tier
                },
            )
            .map(|(_, _, _, _, outcome)| outcome.clone())
    }

    /// Read-only XNU observation of all three policies belonging to ONE
    /// kernel thread identity of ONE process incarnation. A native snapshot
    /// is NOT itself a durable pre-mutation receipt. The r18 prewrite veto
    /// remains mandatory until an exact thread-keyed write-ahead undo journal,
    /// reboot-safe reconciliation and independently verified restoration exist.
    #[cfg(target_os = "macos")]
    pub fn native_thread_policy_snapshot_for_birth(
        pid: u32,
        thread_id: u64,
        birth: (u64, u64),
    ) -> Option<NativeThreadPolicySnapshot> {
        use self::ffi::*;
        use self::mach_sys::*;

        if pid == 0
            || thread_id == 0
            || birth.0 == 0
            || birth.1 >= 1_000_000
            || crate::engine::daemon_helpers::pid_start_time(pid) != birth
        {
            return None;
        }
        unsafe {
            let mut task_port: MachPortT = MACH_PORT_NULL;
            let kr = task_for_pid(mach_task_self(), pid as i32, &mut task_port);
            if kr != KERN_SUCCESS || task_port == MACH_PORT_NULL {
                if task_port != MACH_PORT_NULL {
                    mach_port_deallocate(mach_task_self(), task_port);
                }
                return None;
            }
            let mut thread_list: *mut MachPortT = std::ptr::null_mut();
            let mut thread_count: MachMsgTypeNumberT = 0;
            let enumerate_kr = task_threads(task_port, &mut thread_list, &mut thread_count);
            mach_port_deallocate(mach_task_self(), task_port);
            if enumerate_kr != KERN_SUCCESS || thread_list.is_null() || thread_count == 0 {
                release_thread_list(thread_list, thread_count);
                return None;
            }
            let ports = std::slice::from_raw_parts(thread_list, thread_count as usize);
            let snapshot = find_thread(ports, thread_id, kernel_thread_id).and_then(|port| {
                if kernel_thread_id(port) != Some(thread_id) {
                    return None;
                }
                let latency = native_thread_policy_read(port, THREAD_LATENCY_QOS_POLICY)?;
                let throughput = native_thread_policy_read(port, THREAD_THROUGHPUT_QOS_POLICY)?;
                let affinity = native_thread_policy_read(port, THREAD_AFFINITY_POLICY)?;
                (kernel_thread_id(port) == Some(thread_id)).then_some(NativeThreadPolicySnapshot {
                    pid,
                    start_sec: birth.0,
                    start_usec: birth.1,
                    thread_id,
                    latency,
                    throughput,
                    affinity,
                })
            });
            release_thread_list(thread_list, thread_count);
            // Prevent a sampled policy from migrating to a recycled PID in
            // the gap after releasing Mach send rights. This remains a read,
            // not an atomic authorization for future PID-only operations.
            (crate::engine::daemon_helpers::pid_start_time(pid) == birth)
                .then_some(snapshot)
                .flatten()
        }
    }

    #[cfg(not(target_os = "macos"))]
    pub fn native_thread_policy_snapshot_for_birth(
        _pid: u32,
        _thread_id: u64,
        _birth: (u64, u64),
    ) -> Option<NativeThreadPolicySnapshot> {
        None
    }

    #[cfg(target_os = "macos")]
    fn apply_thread_qos_audited(
        &self,
        pid: u32,
        thread_id: u64,
        tier: ThreadTier,
        birth: (u64, u64),
    ) -> ThreadQoSOutcome {
        use self::ffi::*;
        use self::mach_sys::*;

        if self.permanently_blocked.contains(&pid) {
            return ThreadQoSOutcome::from_diagnostics(MachQoSDiagnostics {
                terminal: MachQoSTerminal::PermanentlyBlocked,
                ..MachQoSDiagnostics::default()
            });
        }

        let still_current =
            || birth.0 != 0 && crate::engine::daemon_helpers::pid_start_time(pid) == birth;
        let stale = || {
            ThreadQoSOutcome::from_diagnostics(MachQoSDiagnostics {
                terminal: MachQoSTerminal::TaskAccessFailed,
                ..MachQoSDiagnostics::default()
            })
        };
        if !still_current() {
            return stale();
        }

        unsafe {
            let mut task_port: MachPortT = MACH_PORT_NULL;
            let task_kr = task_for_pid(mach_task_self(), pid as i32, &mut task_port);
            if task_kr != KERN_SUCCESS || task_port == MACH_PORT_NULL {
                if task_port != MACH_PORT_NULL {
                    mach_port_deallocate(mach_task_self(), task_port);
                }
                return ThreadQoSOutcome::from_diagnostics(MachQoSDiagnostics {
                    task_for_pid: Some(task_kr),
                    terminal: MachQoSTerminal::TaskAccessFailed,
                    ..MachQoSDiagnostics::default()
                });
            }
            if !still_current() {
                mach_port_deallocate(mach_task_self(), task_port);
                return stale();
            }

            let mut thread_list: *mut MachPortT = std::ptr::null_mut();
            let mut thread_count: MachMsgTypeNumberT = 0;
            let threads_kr = task_threads(task_port, &mut thread_list, &mut thread_count);
            mach_port_deallocate(mach_task_self(), task_port);

            if threads_kr != KERN_SUCCESS {
                release_thread_list(thread_list, thread_count);
                return ThreadQoSOutcome::from_diagnostics(MachQoSDiagnostics {
                    task_for_pid: Some(task_kr),
                    thread_enumeration: Some(threads_kr),
                    terminal: MachQoSTerminal::ThreadEnumerationFailed,
                    ..MachQoSDiagnostics::default()
                });
            }
            if thread_list.is_null() || thread_count == 0 {
                release_thread_list(thread_list, thread_count);
                return ThreadQoSOutcome::from_diagnostics(MachQoSDiagnostics {
                    task_for_pid: Some(task_kr),
                    thread_enumeration: Some(threads_kr),
                    terminal: MachQoSTerminal::ThreadListEmpty,
                    ..MachQoSDiagnostics::default()
                });
            }
            let ports = std::slice::from_raw_parts(thread_list, thread_count as usize);
            let Some(target_thread) = find_thread(ports, thread_id, kernel_thread_id) else {
                release_thread_list(thread_list, thread_count);
                return ThreadQoSOutcome::from_diagnostics(MachQoSDiagnostics {
                    task_for_pid: Some(task_kr),
                    thread_enumeration: Some(threads_kr),
                    terminal: MachQoSTerminal::ThreadIndexOutOfRange,
                    ..MachQoSDiagnostics::default()
                });
            };

            // Per-thread Mach changes are *two* independent policy writes.
            // Presently EffectLedger has process-wide undo slots only: no
            // original per-thread latency/throughput pair, kernel thread-ID
            // binding, durable checkpoint, or independent restore ACK exists.
            // Never issue the first write and then try to censor a potentially
            // partial irreversible mutation in DecisionLedger. Continue to
            // permit the separately reversible NICE fallback when task_for_pid
            // is denied, which exits above before this guard.
            //
            // Future direct support requires BOTH an independently sampled
            // exact-thread prior and an already durable per-thread undo. The
            // paired proof is deliberately unavailable in this candidate;
            // neither a cached tier nor a KERN_SUCCESS can manufacture it.
            if !still_current() {
                release_thread_list(thread_list, thread_count);
                return stale();
            }
            if kernel_thread_id(target_thread) != Some(thread_id) {
                release_thread_list(thread_list, thread_count);
                return ThreadQoSOutcome::from_diagnostics(MachQoSDiagnostics {
                    task_for_pid: Some(task_kr),
                    thread_enumeration: Some(threads_kr),
                    terminal: MachQoSTerminal::ThreadIndexOutOfRange,
                    ..MachQoSDiagnostics::default()
                });
            }
            let original_policies_captured = false;
            let per_thread_undo_durable = false;
            if !thread_qos_policy_write_precondition(
                original_policies_captured,
                per_thread_undo_durable,
            ) {
                release_thread_list(thread_list, thread_count);
                return ThreadQoSOutcome::from_diagnostics(MachQoSDiagnostics {
                    task_for_pid: Some(task_kr),
                    thread_enumeration: Some(threads_kr),
                    terminal: MachQoSTerminal::UndoNotDurable,
                    ..MachQoSDiagnostics::default()
                });
            }

            let (latency_tier, throughput_tier) = thread_qos_tier_values(tier);
            let latency_policy = ThreadLatencyQosPolicy {
                thread_latency_qos_tier: latency_tier,
            };
            let latency_kr = thread_policy_set(
                target_thread,
                THREAD_LATENCY_QOS_POLICY,
                &latency_policy as *const _ as *const std::ffi::c_void,
                THREAD_LATENCY_QOS_POLICY_COUNT,
            );

            let throughput_policy = ThreadThroughputQosPolicy {
                thread_throughput_qos_tier: throughput_tier,
            };
            let throughput_kr = thread_policy_set(
                target_thread,
                THREAD_THROUGHPUT_QOS_POLICY,
                &throughput_policy as *const _ as *const std::ffi::c_void,
                THREAD_THROUGHPUT_QOS_POLICY_COUNT,
            );
            release_thread_list(thread_list, thread_count);

            ThreadQoSOutcome::from_diagnostics(MachQoSDiagnostics {
                task_for_pid: Some(task_kr),
                thread_enumeration: Some(threads_kr),
                thread_latency_policy_set: Some(latency_kr),
                thread_throughput_policy_set: Some(throughput_kr),
                terminal: MachQoSTerminal::PolicySetCompleted,
            })
        }
    }

    #[cfg(not(target_os = "macos"))]
    fn apply_thread_qos_audited(
        &self,
        _pid: u32,
        _thread_id: u64,
        _tier: ThreadTier,
        _birth: (u64, u64),
    ) -> ThreadQoSOutcome {
        ThreadQoSOutcome::from_diagnostics(MachQoSDiagnostics {
            terminal: MachQoSTerminal::UnsupportedPlatform,
            ..MachQoSDiagnostics::default()
        })
    }

    /// Assign a thread to a scheduler affinity group on Apple Silicon.
    ///
    /// Uses THREAD_AFFINITY_POLICY which the macOS scheduler treats as a hint.
    /// Threads sharing the same nonzero tag may be coalesced for cache
    /// locality. A tag does not request a performance or efficiency core.
    ///
    /// Returns true on successful policy application; false if the thread or
    /// process is unavailable (e.g., PID died mid-call). On non-macOS targets
    /// this is a no-op that returns false.
    ///
    /// Producers should normally prefer `set_thread_qos`; affinity is useful
    /// only when they can prove that a set of cooperating threads should share
    /// cache locality.
    #[cfg(target_os = "macos")]
    pub fn set_thread_affinity_tag(&self, pid: u32, thread_id: u64, tag: u32) -> bool {
        self.set_thread_affinity_for_birth(
            pid,
            thread_id,
            tag,
            crate::engine::daemon_helpers::pid_start_time(pid),
        )
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn set_thread_affinity_for_birth(
        &self,
        pid: u32,
        thread_id: u64,
        tag: u32,
        birth: (u64, u64),
    ) -> bool {
        if self.permanently_blocked.contains(&pid) {
            // No task port or thread_policy_set can run for a protected PID.
            // The old true-valued 'silent success' was not a physical ACK;
            // an affinity caller may only report true after an actual write.
            return false;
        }
        let still_current =
            || birth.0 != 0 && crate::engine::daemon_helpers::pid_start_time(pid) == birth;
        if !still_current() {
            return false;
        }

        unsafe {
            use self::ffi::*;
            use self::mach_sys::*;

            let mut task_port: MachPortT = MACH_PORT_NULL;
            let kr = task_for_pid(mach_task_self(), pid as i32, &mut task_port);
            if kr != KERN_SUCCESS {
                return false;
            }
            if !still_current() {
                mach_port_deallocate(mach_task_self(), task_port);
                return false;
            }

            let mut thread_list: *mut MachPortT = std::ptr::null_mut();
            let mut thread_count: MachMsgTypeNumberT = 0;
            let kr = task_threads(task_port, &mut thread_list, &mut thread_count);
            mach_port_deallocate(mach_task_self(), task_port);

            if kr != KERN_SUCCESS || thread_list.is_null() || thread_count == 0 {
                if !thread_list.is_null() && thread_count > 0 {
                    for i in 0..thread_count {
                        mach_port_deallocate(mach_task_self(), *thread_list.add(i as usize));
                    }
                    let list_size =
                        (thread_count as u64) * (std::mem::size_of::<MachPortT>() as u64);
                    vm_deallocate(mach_task_self(), thread_list as usize, list_size as usize);
                }
                return false;
            }

            let ports = std::slice::from_raw_parts(thread_list, thread_count as usize);
            let Some(target_thread) = find_thread(ports, thread_id, kernel_thread_id) else {
                release_thread_list(thread_list, thread_count);
                return false;
            };
            // A thread affinity hint is an independent kernel write, not a
            // side effect of an already verified QoS treatment. The current
            // process-wide EffectLedger cannot store the original affinity
            // policy keyed by native thread_id nor restore it after restart.
            // Veto before thread_policy_set; no syscall success or a QoS
            // receipt can synthesize the missing per-thread durable undo.
            if !still_current() || kernel_thread_id(target_thread) != Some(thread_id) {
                release_thread_list(thread_list, thread_count);
                return false;
            }
            let original_affinity_captured = false;
            let affinity_undo_durable = false;
            if !thread_affinity_write_precondition(
                original_affinity_captured,
                affinity_undo_durable,
            ) {
                release_thread_list(thread_list, thread_count);
                return false;
            }
            let affinity_policy = ThreadAffinityPolicy { affinity_tag: tag };
            let kr_aff = thread_policy_set(
                target_thread,
                THREAD_AFFINITY_POLICY,
                &affinity_policy as *const _ as *const std::ffi::c_void,
                THREAD_AFFINITY_POLICY_COUNT,
            );

            for i in 0..thread_count {
                mach_port_deallocate(mach_task_self(), *thread_list.add(i as usize));
            }
            let list_size = (thread_count as u64) * (std::mem::size_of::<MachPortT>() as u64);
            vm_deallocate(mach_task_self(), thread_list as usize, list_size as usize);

            kr_aff == KERN_SUCCESS
        }
    }

    #[cfg(not(target_os = "macos"))]
    pub fn set_thread_affinity_tag(&self, _pid: u32, _thread_id: u64, _tag: u32) -> bool {
        false
    }

    #[cfg(not(target_os = "macos"))]
    pub(crate) fn set_thread_affinity_for_birth(
        &self,
        _pid: u32,
        _thread_id: u64,
        _tag: u32,
        _birth: (u64, u64),
    ) -> bool {
        false
    }

    // ── Phase 2: Direct Mach QoS syscalls ───────────────────────────────

    /// Set task-level latency QoS directly via task_policy_set (replaces `taskpolicy -l`).
    /// ~50µs vs ~5ms for fork/exec.
    pub fn set_latency_qos(&mut self, pid: u32, tier: LatencyTier) -> QoSOutcome {
        self.set_latency_and_throughput(pid, tier, ThroughputTier::Default)
    }

    /// Set task-level throughput QoS directly via task_policy_set (replaces `taskpolicy -t`).
    pub fn set_throughput_qos(&mut self, pid: u32, tier: ThroughputTier) -> QoSOutcome {
        self.set_latency_and_throughput(pid, LatencyTier::Default, tier)
    }

    /// Set both latency and throughput QoS in a single task_for_pid call.
    pub fn set_latency_and_throughput(
        &mut self,
        pid: u32,
        latency: LatencyTier,
        throughput: ThroughputTier,
    ) -> QoSOutcome {
        self.set_latency_and_throughput_for_birth(
            pid,
            latency,
            throughput,
            crate::engine::daemon_helpers::pid_start_time(pid),
        )
    }

    #[cfg(target_os = "macos")]
    fn set_task_qos_on_port(
        &mut self,
        pid: u32,
        port: ffi::MachPortT,
        policy: &ffi::TaskQosPolicy,
    ) -> Result<bool, i32> {
        let requested = (
            policy.task_latency_qos_tier,
            policy.task_throughput_qos_tier,
        );
        // New/different requests keep the old single-write path. Only exact
        // repeat hints pay for readback; the hint alone never authorizes skip.
        let probe = self.task_qos_hint.get(&pid) == Some(&requested);
        let result = write_task_qos_policy_if_changed(port, policy, probe);
        if result.is_ok() {
            if self.task_qos_hint.len() >= 4096 && !self.task_qos_hint.contains_key(&pid) {
                self.task_qos_hint.clear();
            }
            self.task_qos_hint.insert(pid, requested);
        } else {
            self.task_qos_hint.remove(&pid);
        }
        result
    }

    #[cfg(target_os = "macos")]
    pub fn set_latency_and_throughput_for_birth(
        &mut self,
        pid: u32,
        latency: LatencyTier,
        throughput: ThroughputTier,
        birth: (u64, u64),
    ) -> QoSOutcome {
        use crate::engine::daemon_helpers::pid_start_time;
        let stale = || QoSOutcome {
            pid,
            tier: SchedulingTier::Normal,
            success: false,
            mutated: false,
            error: Some("process identity changed before task QoS".into()),
        };
        if birth.0 == 0 || pid_start_time(pid) != birth {
            return stale();
        }
        if self.permanently_blocked.contains(&pid) || Self::is_sip_protected(pid) {
            self.mark_blocked(pid);
            return QoSOutcome {
                pid,
                tier: SchedulingTier::Normal,
                success: false,
                mutated: false,
                error: Some("protected process".into()),
            };
        }

        unsafe {
            use self::ffi::*;
            use self::mach_sys::*;

            let mut task_port: MachPortT = MACH_PORT_NULL;
            let kr = task_for_pid(mach_task_self(), pid as i32, &mut task_port);

            if kr != KERN_SUCCESS {
                self.mark_blocked(pid);
                return QoSOutcome {
                    pid,
                    tier: SchedulingTier::Normal,
                    success: false,
                    mutated: false,
                    error: Some(format!("task_for_pid failed: kern_return={kr}")),
                };
            }

            let lat_tier = match latency {
                LatencyTier::Interactive => LATENCY_QOS_TIER_0,
                LatencyTier::Default => LATENCY_QOS_TIER_UNSPECIFIED,
                LatencyTier::Background => LATENCY_QOS_TIER_5,
            };
            let thr_tier = match throughput {
                ThroughputTier::High => THROUGHPUT_QOS_TIER_0,
                ThroughputTier::Default => THROUGHPUT_QOS_TIER_UNSPECIFIED,
                ThroughputTier::Low => THROUGHPUT_QOS_TIER_5,
            };

            let policy = TaskQosPolicy {
                task_latency_qos_tier: lat_tier,
                task_throughput_qos_tier: thr_tier,
            };

            if pid_start_time(pid) != birth {
                mach_port_deallocate(mach_task_self(), task_port);
                return stale();
            }
            let result = self.set_task_qos_on_port(pid, task_port, &policy);
            mach_port_deallocate(mach_task_self(), task_port);
            QoSOutcome {
                pid,
                tier: SchedulingTier::Normal,
                success: result.is_ok(),
                mutated: matches!(result, Ok(true)),
                error: result
                    .err()
                    .map(|kr| format!("task_policy_set(QOS) failed: kern_return={kr}")),
            }
        }
    }

    #[cfg(not(target_os = "macos"))]
    pub fn set_latency_and_throughput_for_birth(
        &mut self,
        pid: u32,
        _latency: LatencyTier,
        _throughput: ThroughputTier,
        _birth: (u64, u64),
    ) -> QoSOutcome {
        QoSOutcome {
            pid,
            tier: SchedulingTier::Normal,
            success: false,
            mutated: false,
            error: Some("QoS tiers only available on macOS".into()),
        }
    }

    /// Apply I/O tier directly via task_policy_set (replaces `taskpolicy -d`).
    /// Falls back to CLI when task_for_pid fails.
    #[cfg(target_os = "macos")]
    pub fn set_io_tier(&mut self, pid: u32, io_tier: i32) -> bool {
        self.set_io_tier_for_birth(
            pid,
            io_tier,
            crate::engine::daemon_helpers::pid_start_time(pid),
        )
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn set_io_tier_for_birth(
        &mut self,
        pid: u32,
        io_tier: i32,
        birth: (u64, u64),
    ) -> bool {
        use crate::engine::daemon_helpers::pid_start_time;
        if birth.0 == 0 || pid_start_time(pid) != birth {
            return false;
        }
        if self.permanently_blocked.contains(&pid) || Self::is_sip_protected(pid) {
            self.mark_blocked(pid);
            return false;
        }
        // Skip task_for_pid syscall when IO tier unchanged — same idea as
        // current_tier cache for QoS tier. Eliminates the dominant source of
        // unnecessary Mach port lookups when process count exceeds IoShaper's
        // MAX_TRACKED_PIDS cache.
        if self.io_tier_cache.get(&pid) == Some(&(birth, io_tier)) {
            return true;
        }

        unsafe {
            use self::ffi::*;
            use self::mach_sys::*;

            let mut task_port: MachPortT = MACH_PORT_NULL;
            let kr = task_for_pid(mach_task_self(), pid as i32, &mut task_port);

            if kr != KERN_SUCCESS {
                self.mark_blocked(pid);
                return false;
            }

            if pid_start_time(pid) != birth {
                mach_port_deallocate(mach_task_self(), task_port);
                return false;
            }

            // TASK_CATEGORY_POLICY with the appropriate role handles I/O priority
            // routing. The io_tier value maps to task role:
            // 0 = Foreground (Interactive I/O)
            // 1-2 = Normal/Utility
            // 3-4 = Background (Throttled/Passive)
            let role = match io_tier {
                0 => TASK_FOREGROUND_APPLICATION,
                1 | 2 => TASK_UNSPECIFIED,
                _ => TASK_BACKGROUND_APPLICATION,
            };

            let policy = TaskCategoryPolicy { role };
            let kr2 = task_policy_set(
                task_port,
                TASK_CATEGORY_POLICY,
                &policy as *const _ as *const std::ffi::c_void,
                TASK_CATEGORY_POLICY_COUNT,
            );

            mach_port_deallocate(mach_task_self(), task_port);
            let ok = kr2 == KERN_SUCCESS;
            if ok {
                self.io_tier_cache.insert(pid, (birth, io_tier));
            }
            ok
        }
    }

    #[cfg(not(target_os = "macos"))]
    pub fn set_io_tier(&mut self, _pid: u32, _io_tier: i32) -> bool {
        false
    }

    #[cfg(not(target_os = "macos"))]
    pub(crate) fn set_io_tier_for_birth(
        &mut self,
        _pid: u32,
        _tier: i32,
        _birth: (u64, u64),
    ) -> bool {
        false
    }

    // ── App Nap (TASK_SUPPRESSION_POLICY) ───────────────────────────────

    /// Apply or remove App Nap suppression for a process.
    ///
    /// When `suppressed=true`, the process runs at severely reduced priority:
    /// low CPU, throttled timers, throttled disk I/O — identical to macOS App Nap.
    /// Unlike SIGSTOP, the process continues running; transitions are invisible.
    ///
    /// Returns true if the syscall succeeded, or if a repeated suppression was
    /// already cached. A release with an empty cache is not success: restart
    /// restores the effect ledger into a new manager, and reconcile must try
    /// the syscall instead of reporting the undo.
    #[cfg(target_os = "macos")]
    pub fn set_app_nap(&mut self, pid: u32, suppressed: bool) -> bool {
        let birth = if suppressed {
            crate::engine::daemon_helpers::pid_start_time(pid)
        } else {
            let Some(&birth) = self.app_napped.get(&pid) else {
                return false;
            };
            birth
        };
        self.set_app_nap_for_birth(pid, suppressed, birth)
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn set_app_nap_for_birth(
        &mut self,
        pid: u32,
        suppressed: bool,
        birth: (u64, u64),
    ) -> bool {
        use crate::engine::daemon_helpers::pid_start_time;
        if birth.0 == 0 || pid_start_time(pid) != birth {
            return false;
        }
        if self.permanently_blocked.contains(&pid) || Self::is_sip_protected(pid) {
            self.mark_blocked(pid);
            return false;
        }
        // Skip a repeated suppression. A release is not confirmed by an empty
        // cache: restart restores the effect ledger into a new manager, and
        // reconcile must attempt the syscall instead of reporting the undo.
        if app_nap_repeat_is_cached(suppressed, self.app_napped.get(&pid) == Some(&birth)) {
            return true;
        }

        unsafe {
            use self::ffi::*;
            use self::mach_sys::*;

            let mut task_port: MachPortT = MACH_PORT_NULL;
            let kr = task_for_pid(mach_task_self(), pid as i32, &mut task_port);
            if kr != KERN_SUCCESS {
                self.mark_blocked(pid);
                return false;
            }
            if pid_start_time(pid) != birth {
                mach_port_deallocate(mach_task_self(), task_port);
                return false;
            }

            let policy = if suppressed {
                TaskSuppressionPolicy {
                    active: 1,
                    lowpri_cpu: 1,
                    timer_throttle: LATENCY_QOS_TIER_5,
                    disk_throttle: 1,
                    cpu_limit: 0,
                    suspend: 0,
                    throughput_qos: THROUGHPUT_QOS_TIER_5,
                    suppressed_cpu: 1,
                    background_sockets: 1,
                }
            } else {
                TaskSuppressionPolicy {
                    active: 0,
                    lowpri_cpu: 0,
                    timer_throttle: LATENCY_QOS_TIER_UNSPECIFIED,
                    disk_throttle: 0,
                    cpu_limit: 0,
                    suspend: 0,
                    throughput_qos: THROUGHPUT_QOS_TIER_UNSPECIFIED,
                    suppressed_cpu: 0,
                    background_sockets: 0,
                }
            };

            let kr2 = task_policy_set(
                task_port,
                TASK_SUPPRESSION_POLICY,
                &policy as *const _ as *const std::ffi::c_void,
                TASK_SUPPRESSION_POLICY_COUNT,
            );
            mach_port_deallocate(mach_task_self(), task_port);

            if kr2 == KERN_SUCCESS {
                // EffectLedger phase-2: this is the single chokepoint where
                // App-Nap suppression flips, so register/drop the TTL-bounded
                // reversal backstop here. reconcile_global re-calls
                // set_app_nap(pid,false) for any entry that outlives its TTL
                // (e.g. the daemon restarted while a pid stayed napped), and
                // forget_global on release keeps the two paths from racing.
                let effect = crate::engine::effect_ledger::AppliedEffect::AppNap { pid };
                // This is a SECOND native task_policy_get on an exact-birth
                // task port, not the setter's return or our cached state.
                // A possible suppression without readable ACK still needs
                // a durable rollback; a possible release without ACK cannot
                // delete one.
                let native_ack = Self::native_app_nap_matches_for_birth(pid, birth, suppressed);
                if suppressed {
                    self.app_napped.insert(pid, birth);
                    crate::engine::effect_ledger::record_global(
                        effect,
                        crate::engine::effect_ledger::DEFAULT_TTL,
                        birth,
                        "wake-storm/llm: app-nap suppression",
                    );
                } else {
                    if native_ack != Some(true) {
                        return false;
                    }
                    self.app_napped.remove(&pid);
                    crate::engine::effect_ledger::forget_global_if_justification_and_birth(
                        &effect,
                        "wake-storm/llm: app-nap suppression",
                        birth,
                    );
                }
                native_ack == Some(true)
            } else {
                false
            }
        }
    }

    #[cfg(not(target_os = "macos"))]
    pub fn set_app_nap(&mut self, _pid: u32, _suppressed: bool) -> bool {
        false
    }

    /// Whether a PID is currently App-Napped.
    pub fn is_app_napped(&self, pid: u32) -> bool {
        self.app_napped
            .get(&pid)
            .is_some_and(|birth| crate::engine::daemon_helpers::pid_start_time(pid) == *birth)
    }

    /// Last I/O tier this manager installed for `pid`.
    ///
    /// Snapshot this before `set_io_tier`. That call returns true for a cache
    /// hit without a syscall, which is the right answer for a shaper that only
    /// needs the tier held, and the wrong answer for a boost or throttle that
    /// would otherwise report the hit as a new mutation.
    pub fn cached_io_tier(&self, pid: u32) -> Option<i32> {
        self.io_tier_cache.get(&pid).and_then(|(birth, tier)| {
            (crate::engine::daemon_helpers::pid_start_time(pid) == *birth).then_some(*tier)
        })
    }

    /// App Nap release is refused before the suppression syscall when the
    /// process is already blocked or its executable is SIP-protected.
    pub fn app_nap_release_is_protected(&self, pid: u32) -> bool {
        self.permanently_blocked.contains(&pid) || Self::is_sip_protected(pid)
    }

    /// Release App Nap from all tracked PIDs (e.g. on wake from sleep).
    pub fn release_all_app_nap(&mut self) {
        let pids = self.app_napped_pids();
        for pid in pids {
            self.set_app_nap(pid, false);
        }
    }

    // ── Real-Time UI Thread Boost (THREAD_TIME_CONSTRAINT_POLICY) ────────

    /// Apply real-time scheduling constraint to the foreground app's main thread.
    ///
    /// Guarantees `computation` ns of CPU within every `period` ns window.
    /// This prevents UI hitches when P-cores are saturated by background work
    /// (e.g., LLM inference + browser open simultaneously).
    ///
    /// Uses conservative values: 2ms/10ms, preemptible — safe for any app.
    ///
    /// Returns true if applied successfully.
    #[cfg(target_os = "macos")]
    pub fn set_realtime_boost(
        &mut self,
        identity: &crate::engine::process_identity::ProcessIdentity,
    ) -> bool {
        let pid = identity.pid;
        if !identity.is_still_valid()
            || self.permanently_blocked.contains(&pid)
            || Self::is_sip_protected(pid)
        {
            return false;
        }

        unsafe {
            use self::ffi::*;
            use self::mach_sys::*;

            let mut task_port: MachPortT = MACH_PORT_NULL;
            let kr = task_for_pid(mach_task_self(), pid as i32, &mut task_port);
            if kr != KERN_SUCCESS {
                self.mark_blocked(pid);
                return false;
            }
            if !identity.is_still_valid() {
                mach_port_deallocate(mach_task_self(), task_port);
                return false;
            }

            let mut thread_list: *mut MachPortT = std::ptr::null_mut();
            let mut thread_count: MachMsgTypeNumberT = 0;
            let kr2 = task_threads(task_port, &mut thread_list, &mut thread_count);
            mach_port_deallocate(mach_task_self(), task_port);

            if kr2 != KERN_SUCCESS || thread_list.is_null() || thread_count == 0 {
                return false;
            }

            // Apply RT constraint to thread 0 (main/UI thread).
            let main_thread = *thread_list;
            let policy = ThreadTimeConstraintPolicy {
                period: 10_000_000,     // 10 ms
                computation: 2_000_000, // 2 ms guaranteed per period
                constraint: 5_000_000,  // must be scheduled within 5 ms
                preemptible: 1,         // allow preemption (safe)
            };
            let kr3 = thread_policy_set(
                main_thread,
                THREAD_TIME_CONSTRAINT_POLICY,
                &policy as *const _ as *const std::ffi::c_void,
                THREAD_TIME_CONSTRAINT_POLICY_COUNT,
            );

            // Deallocate all thread ports.
            for i in 0..thread_count {
                mach_port_deallocate(mach_task_self(), *thread_list.add(i as usize));
            }
            let list_size = (thread_count as u64) * (std::mem::size_of::<MachPortT>() as u64);
            vm_deallocate(mach_task_self(), thread_list as usize, list_size as usize);

            kr3 == KERN_SUCCESS
        }
    }

    #[cfg(not(target_os = "macos"))]
    pub fn set_realtime_boost(
        &mut self,
        _identity: &crate::engine::process_identity::ProcessIdentity,
    ) -> bool {
        false
    }

    /// Remove RT constraint from a process's main thread (restore default scheduling).
    #[cfg(target_os = "macos")]
    pub fn clear_realtime_boost(
        &mut self,
        identity: &crate::engine::process_identity::ProcessIdentity,
    ) -> bool {
        let pid = identity.pid;
        if !identity.is_still_valid() || self.permanently_blocked.contains(&pid) {
            return false;
        }

        unsafe {
            use self::ffi::*;
            use self::mach_sys::*;

            let mut task_port: MachPortT = MACH_PORT_NULL;
            let kr = task_for_pid(mach_task_self(), pid as i32, &mut task_port);
            if kr != KERN_SUCCESS {
                return false;
            }
            if !identity.is_still_valid() {
                mach_port_deallocate(mach_task_self(), task_port);
                return false;
            }

            let mut thread_list: *mut MachPortT = std::ptr::null_mut();
            let mut thread_count: MachMsgTypeNumberT = 0;
            let kr2 = task_threads(task_port, &mut thread_list, &mut thread_count);
            mach_port_deallocate(mach_task_self(), task_port);

            if kr2 != KERN_SUCCESS || thread_list.is_null() || thread_count == 0 {
                return false;
            }

            // Fight-hunt fix (2026-06-10): the old body wrote a zero-period
            // TIME_CONSTRAINT policy as the "reset" — XNU rejects degenerate
            // constraint params (KERN_INVALID_ARGUMENT), so the clear FAILED
            // silently and the thread stayed in the realtime band after the
            // app lost focus. The de-focused app then competed in RT against
            // the newly-focused app's UI thread — visible jank on every app
            // switch. Canonical revert: THREAD_EXTENDED_POLICY timeshare=1.
            let main_thread = *thread_list;
            let policy = ThreadExtendedPolicy { timeshare: 1 };
            let kr3 = thread_policy_set(
                main_thread,
                THREAD_EXTENDED_POLICY,
                &policy as *const _ as *const std::ffi::c_void,
                THREAD_EXTENDED_POLICY_COUNT,
            );

            for i in 0..thread_count {
                mach_port_deallocate(mach_task_self(), *thread_list.add(i as usize));
            }
            let list_size = (thread_count as u64) * (std::mem::size_of::<MachPortT>() as u64);
            vm_deallocate(mach_task_self(), thread_list as usize, list_size as usize);

            kr3 == KERN_SUCCESS
        }
    }

    #[cfg(not(target_os = "macos"))]
    pub fn clear_realtime_boost(
        &mut self,
        _identity: &crate::engine::process_identity::ProcessIdentity,
    ) -> bool {
        false
    }

    /// Preview the existing SIP refusal, without granting mutation authority
    /// or claiming that the remaining nice adjustment will succeed.
    pub fn boost_task_policy_will_be_skipped(pid: u32) -> bool {
        Self::is_sip_protected(pid)
    }

    // ── Private ───────────────────────────────────────────────────────────

    /// Check if a PID's executable lives in a SIP-protected path.
    #[cfg(target_os = "macos")]
    fn is_sip_protected(pid: u32) -> bool {
        let mut buf = [0u8; 1024];
        let ret = unsafe { ffi::proc_pidpath(pid as i32, buf.as_mut_ptr(), buf.len() as u32) };
        if ret <= 0 || ret as usize > buf.len() {
            return true;
        }
        let path = &buf[..ret as usize];
        path.starts_with(b"/System/")
            || path.starts_with(b"/usr/libexec/")
            || path.starts_with(b"/usr/sbin/")
            || path.starts_with(b"/usr/bin/")
            || path.starts_with(b"/sbin/")
            || path.starts_with(b"/Library/PrivilegedHelperTools/")
            || path.starts_with(b"/usr/local/")
    }

    #[cfg(not(target_os = "macos"))]
    fn is_sip_protected(_pid: u32) -> bool {
        false
    }

    #[cfg(target_os = "macos")]
    fn apply_task_policy_if(
        &self,
        pid: u32,
        tier: SchedulingTier,
        authorized: &mut impl FnMut() -> bool,
    ) -> (QoSOutcome, bool) {
        use self::ffi::*;
        use self::mach_sys::*;

        let role = match tier {
            SchedulingTier::Foreground => TASK_FOREGROUND_APPLICATION,
            SchedulingTier::Normal => TASK_UNSPECIFIED,
            SchedulingTier::Background => TASK_BACKGROUND_APPLICATION,
        };

        unsafe {
            let mut task_port: MachPortT = MACH_PORT_NULL;
            let kr = task_for_pid(mach_task_self(), pid as i32, &mut task_port);

            if kr != KERN_SUCCESS {
                return (
                    QoSOutcome {
                        pid,
                        tier,
                        success: false,
                        mutated: false,
                        error: Some(format!("task_for_pid failed: kern_return={kr}")),
                    },
                    false,
                );
            }

            let policy = TaskCategoryPolicy { role };
            if !authorized() {
                mach_port_deallocate(mach_task_self(), task_port);
                return (
                    QoSOutcome {
                        pid,
                        tier,
                        success: true,
                        mutated: false,
                        error: None,
                    },
                    true,
                );
            }
            let kr2 = task_policy_set(
                task_port,
                TASK_CATEGORY_POLICY,
                &policy as *const _ as *const std::ffi::c_void,
                TASK_CATEGORY_POLICY_COUNT,
            );

            mach_port_deallocate(mach_task_self(), task_port);

            if kr2 != KERN_SUCCESS {
                return (
                    QoSOutcome {
                        pid,
                        tier,
                        success: false,
                        mutated: false,
                        error: Some(format!("task_policy_set failed: kern_return={kr2}")),
                    },
                    false,
                );
            }
        }

        (
            QoSOutcome {
                pid,
                tier,
                success: true,
                mutated: true,
                error: None,
            },
            false,
        )
    }

    #[cfg(not(target_os = "macos"))]
    fn apply_task_policy_if(
        &self,
        pid: u32,
        tier: SchedulingTier,
        authorized: &mut impl FnMut() -> bool,
    ) -> (QoSOutcome, bool) {
        let authority_denied = !authorized();
        (
            QoSOutcome {
                pid,
                tier,
                success: authority_denied,
                mutated: false,
                error: (!authority_denied)
                    .then(|| "task_policy_set only available on macOS".into()),
            },
            authority_denied,
        )
    }

    // ── Mach port accounting ─────────────────────────────────────────────

    /// Count the number of Mach port rights held by a process.
    ///
    /// Processes with >5000 ports are typically leaking or flooding IPC.
    /// Normal healthy apps hold 50-500 ports.  Browsers/Electron can reach
    /// 2000-3000 legitimately.  Anything above 5000 is suspicious.
    ///
    /// Requires root (calls `task_for_pid`).  Returns `None` if the process
    /// is dead or inaccessible.
    #[cfg(target_os = "macos")]
    pub fn get_mach_port_count(&self, pid: u32) -> Option<u32> {
        use ffi::*;
        let self_task = unsafe { mach_task_self() };
        let mut task: MachPortT = mach_sys::MACH_PORT_NULL;
        let kr = unsafe { task_for_pid(self_task, pid as libc::pid_t, &mut task) };
        if kr != mach_sys::KERN_SUCCESS || task == mach_sys::MACH_PORT_NULL {
            return None;
        }

        let mut names: *mut MachPortT = std::ptr::null_mut();
        let mut names_cnt: MachMsgTypeNumberT = 0;
        let mut types: *mut MachMsgTypeNumberT = std::ptr::null_mut();
        let mut types_cnt: MachMsgTypeNumberT = 0;

        let kr = unsafe {
            mach_port_names(task, &mut names, &mut names_cnt, &mut types, &mut types_cnt)
        };

        // Deallocate the task port ASAP.
        unsafe { mach_port_deallocate(self_task, task) };

        if kr != mach_sys::KERN_SUCCESS {
            return None;
        }

        // Free the kernel-allocated arrays.
        if !names.is_null() && names_cnt > 0 {
            unsafe {
                vm_deallocate(
                    self_task,
                    names as usize,
                    names_cnt as usize * std::mem::size_of::<MachPortT>(),
                );
            }
        }
        if !types.is_null() && types_cnt > 0 {
            unsafe {
                vm_deallocate(
                    self_task,
                    types as usize,
                    types_cnt as usize * std::mem::size_of::<MachMsgTypeNumberT>(),
                );
            }
        }

        Some(names_cnt)
    }

    #[cfg(not(target_os = "macos"))]
    pub fn get_mach_port_count(&self, _pid: u32) -> Option<u32> {
        None
    }
}

impl Default for MachQoSManager {
    fn default() -> Self {
        Self::new()
    }
}

// ── Helper: map our ProcessTier → SchedulingTier ──────────────────────────────

use crate::engine::process_classifier::ProcessTier;

/// Map a classifier tier to the correct Mach scheduling tier.
pub fn tier_for_process(process_tier: ProcessTier) -> SchedulingTier {
    match process_tier {
        ProcessTier::ActiveForeground => SchedulingTier::Foreground,
        ProcessTier::BackgroundVisible => SchedulingTier::Normal,
        ProcessTier::AppHelper => SchedulingTier::Normal,
        ProcessTier::SystemEssential => SchedulingTier::Foreground,
        ProcessTier::SilentDaemon => SchedulingTier::Background,
        ProcessTier::Stale => SchedulingTier::Background,
        ProcessTier::ZombieOrphan => SchedulingTier::Background,
        ProcessTier::Telemetry => SchedulingTier::Background,
    }
}

// ── Batch task enumeration via processor_set_tasks_with_flavor ─────────────

/// TASK_FLAVOR_READ: read-only task port (sufficient for mach_port_names / thread enumeration).
#[cfg(target_os = "macos")]
const TASK_FLAVOR_READ: i32 = 1;

/// Enumerate all tasks in a single Mach call.
///
/// Returns `Vec<(task_port, pid)>`.
/// **Caller must deallocate the task ports** via `mach_port_deallocate`
/// after use (or use `with_all_tasks` for automatic cleanup).
///
/// Requires root (host_processor_set_priv needs host_priv port).
/// Returns an empty Vec without root or on error.
#[cfg(target_os = "macos")]
pub fn enumerate_all_tasks() -> Vec<(u32, i32)> {
    use self::ffi::*;
    use self::mach_sys::*;

    unsafe {
        let host = super::host_port::HostPort::acquire();

        // Step 1: Get processor set name(s).
        let mut pset_list: *mut MachPortT = std::ptr::null_mut();
        let mut pset_count: MachMsgTypeNumberT = 0;
        let kr = host_processor_sets(host.raw(), &mut pset_list, &mut pset_count);
        if kr != KERN_SUCCESS || pset_list.is_null() || pset_count == 0 {
            return Vec::new();
        }

        // Step 2: Get privileged port for first (and usually only) pset.
        let pset_name = *pset_list;
        let mut pset_priv: MachPortT = MACH_PORT_NULL;
        let kr = host_processor_set_priv(host.raw(), pset_name, &mut pset_priv);

        // Deallocate pset_list array.
        vm_deallocate(
            mach_task_self(),
            pset_list as usize,
            pset_count as usize * std::mem::size_of::<MachPortT>(),
        );
        // Deallocate pset name port.
        mach_port_deallocate(mach_task_self(), pset_name);

        if kr != KERN_SUCCESS || pset_priv == MACH_PORT_NULL {
            return Vec::new();
        }

        // Step 3: Get all task ports via processor_set_tasks_with_flavor.
        let mut task_list: *mut MachPortT = std::ptr::null_mut();
        let mut task_count: MachMsgTypeNumberT = 0;
        let kr = processor_set_tasks_with_flavor(
            pset_priv,
            TASK_FLAVOR_READ,
            &mut task_list,
            &mut task_count,
        );
        mach_port_deallocate(mach_task_self(), pset_priv);

        if kr != KERN_SUCCESS || task_list.is_null() || task_count == 0 {
            return Vec::new();
        }

        // Step 4: Map task ports → PIDs.
        let mut result = Vec::with_capacity(task_count as usize);
        for i in 0..task_count {
            let task = *task_list.add(i as usize);
            let mut pid: i32 = 0;
            let kr = pid_for_task(task, &mut pid);
            if kr == KERN_SUCCESS {
                result.push((task, pid));
            } else {
                // Can't identify — deallocate and skip.
                mach_port_deallocate(mach_task_self(), task);
            }
        }

        // Deallocate the task list array (but NOT the individual task ports —
        // caller owns them via the result Vec).
        vm_deallocate(
            mach_task_self(),
            task_list as usize,
            task_count as usize * std::mem::size_of::<MachPortT>(),
        );

        result
    }
}

#[cfg(not(target_os = "macos"))]
pub fn enumerate_all_tasks() -> Vec<(u32, i32)> {
    Vec::new()
}

/// Convenience: enumerate all tasks, call `f(task_port, pid)` for each,
/// then deallocate all task ports automatically.
#[cfg(target_os = "macos")]
pub fn with_all_tasks<F: FnMut(u32, i32)>(mut f: F) {
    let tasks = enumerate_all_tasks();
    for &(task, pid) in &tasks {
        f(task, pid);
    }
    // Deallocate all task ports.
    for &(task, _) in &tasks {
        unsafe {
            ffi::mach_port_deallocate(ffi::mach_task_self(), task);
        }
    }
}

#[cfg(not(target_os = "macos"))]
pub fn with_all_tasks<F: FnMut(u32, i32)>(_f: F) {}

/// Batch Mach port counting: get port counts for all accessible processes
/// in a single `processor_set_tasks_with_flavor` call instead of N×`task_for_pid`.
///
/// Returns `Vec<(pid, port_count)>`.
#[cfg(target_os = "macos")]
pub fn batch_mach_port_counts() -> Vec<(i32, u32)> {
    use self::ffi::*;
    use self::mach_sys::*;

    let tasks = enumerate_all_tasks();
    let mut result = Vec::with_capacity(tasks.len());

    let self_task = unsafe { mach_task_self() };

    for &(task, pid) in &tasks {
        // Count ports on this task.
        let mut names: *mut MachPortT = std::ptr::null_mut();
        let mut names_cnt: MachMsgTypeNumberT = 0;
        let mut types: *mut MachMsgTypeNumberT = std::ptr::null_mut();
        let mut types_cnt: MachMsgTypeNumberT = 0;

        let kr = unsafe {
            mach_port_names(task, &mut names, &mut names_cnt, &mut types, &mut types_cnt)
        };

        if kr == KERN_SUCCESS {
            // Free the kernel-allocated arrays.
            if !names.is_null() && names_cnt > 0 {
                unsafe {
                    vm_deallocate(
                        self_task,
                        names as usize,
                        names_cnt as usize * std::mem::size_of::<MachPortT>(),
                    );
                }
            }
            if !types.is_null() && types_cnt > 0 {
                unsafe {
                    vm_deallocate(
                        self_task,
                        types as usize,
                        types_cnt as usize * std::mem::size_of::<MachMsgTypeNumberT>(),
                    );
                }
            }
            result.push((pid, names_cnt));
        }

        // Deallocate the task port.
        unsafe { mach_port_deallocate(self_task, task) };
    }

    result
}

#[cfg(not(target_os = "macos"))]
pub fn batch_mach_port_counts() -> Vec<(i32, u32)> {
    Vec::new()
}

/// A repeated suppression can skip the syscall. A release cannot: an empty
/// cache after restart is not proof the kernel suppression is gone.
fn app_nap_repeat_is_cached(suppressed: bool, cached: bool) -> bool {
    suppressed && cached
}

/// A cache hit is the previous install, not a mutation in this call.
pub(crate) fn io_tier_counts_as_mutation(
    before: Option<i32>,
    requested: i32,
    accepted: bool,
) -> bool {
    accepted && before != Some(requested)
}

#[cfg(test)]
mod tests {
    #[test]
    #[cfg(target_os = "macos")]
    fn app_nap_exact_task_suppression_readback_rejects_partial_restore() {
        use super::{ffi::TaskSuppressionPolicy, mach_sys, MachQoSManager};
        let native = MachQoSManager::native_app_nap_policy_matches;
        let off = TaskSuppressionPolicy {
            active: 0,
            lowpri_cpu: 0,
            timer_throttle: mach_sys::LATENCY_QOS_TIER_UNSPECIFIED,
            disk_throttle: 0,
            cpu_limit: 0,
            suspend: 0,
            throughput_qos: mach_sys::THROUGHPUT_QOS_TIER_UNSPECIFIED,
            suppressed_cpu: 0,
            background_sockets: 0,
        };
        assert!(native(&off, false, false));
        assert!(!native(&off, false, true));
        let on = TaskSuppressionPolicy {
            active: 1,
            lowpri_cpu: 1,
            timer_throttle: mach_sys::LATENCY_QOS_TIER_5,
            disk_throttle: 1,
            cpu_limit: 0,
            suspend: 0,
            throughput_qos: mach_sys::THROUGHPUT_QOS_TIER_5,
            suppressed_cpu: 1,
            background_sockets: 1,
        };
        assert!(native(&on, false, true));
        assert!(!native(&on, false, false));
        assert!(
            native(&on, true, false),
            "kernel default overrides returned policy"
        );
        assert!(!native(&on, true, true));
        let partial = TaskSuppressionPolicy {
            active: 0,
            suppressed_cpu: 0,
            ..on
        };
        assert!(
            !native(&partial, false, false),
            "residual throttles are not full undo"
        );
        assert!(
            !native(&partial, false, true),
            "inactive is not an applied nap"
        );
        assert_eq!(
            mach_sys::TASK_SUPPRESSION_POLICY_COUNT as usize,
            std::mem::size_of::<TaskSuppressionPolicy>() / std::mem::size_of::<i32>(),
            "kernel flavor count must describe all fields read back"
        );
    }

    #[test]
    fn native_task_category_requires_exact_role_not_merely_non_normal_or_cached_qos() {
        use super::{mach_sys, MachQoSManager, SchedulingTier};
        let verified = MachQoSManager::native_category_matches_tier;
        assert!(verified(
            mach_sys::TASK_BACKGROUND_APPLICATION,
            false,
            SchedulingTier::Background,
        ));
        assert!(!verified(
            mach_sys::TASK_FOREGROUND_APPLICATION,
            false,
            SchedulingTier::Background,
        ));
        assert!(!verified(
            mach_sys::TASK_CONTROL_APPLICATION,
            false,
            SchedulingTier::Background,
        ));
        assert!(!verified(
            mach_sys::TASK_BACKGROUND_APPLICATION,
            true,
            SchedulingTier::Background,
        ));
        assert!(verified(
            mach_sys::TASK_BACKGROUND_APPLICATION,
            true,
            SchedulingTier::Normal,
        ));
        assert!(verified(
            mach_sys::TASK_UNSPECIFIED,
            false,
            SchedulingTier::Normal,
        ));
        assert!(!verified(
            mach_sys::TASK_BACKGROUND_APPLICATION,
            false,
            SchedulingTier::Normal,
        ));
    }
    #[test]
    #[cfg(target_os = "macos")]
    fn native_kernel_qos_readback_skips_unchanged_self_policy() {
        let port = unsafe { super::ffi::mach_task_self() };
        let policy =
            super::read_task_qos_policy(port).expect("self task override must be readable");
        assert_eq!(
            super::write_task_qos_policy_if_changed(port, &policy, true),
            Ok(false)
        );
        let after = super::read_task_qos_policy(port).unwrap();
        assert_eq!(
            (after.task_latency_qos_tier, after.task_throughput_qos_tier),
            (
                policy.task_latency_qos_tier,
                policy.task_throughput_qos_tier
            )
        );
    }
    #[test]
    fn kernel_qos_equal_readback_skips_writes_but_unknown_readback_does_not() {
        use std::cell::Cell;
        let writes = Cell::new(0);
        let requested = (0xff0001, 0xfe0001);
        let result = super::write_qos_if_changed_with(
            requested,
            || Some(requested),
            || {
                writes.set(writes.get() + 1);
                Ok(())
            },
        );
        assert_eq!(result, Ok(false));
        assert_eq!(writes.get(), 0);
        assert_eq!(
            super::write_qos_if_changed_with(
                requested,
                || None,
                || {
                    writes.set(writes.get() + 1);
                    Ok(())
                }
            ),
            Ok(true)
        );
        assert_eq!(writes.get(), 1);
        assert_eq!(
            super::write_qos_if_changed_with(requested, || Some((0, 0)), || Err(5)),
            Err(5)
        );
    }
    #[test]
    fn task_access_denial_is_identity_bound_and_not_a_policy_failure() {
        use crate::engine::process_identity::ProcessIdentity;
        let identity = ProcessIdentity {
            pid: 42,
            start_sec: 10,
            start_usec: 2,
            name: "renderer".into(),
        };
        let mut manager = super::MachQoSManager::new();
        manager.store_task_access_denial(identity.clone(), "task_policy_set failed: kern_return=5");
        assert!(manager.task_access_denied.is_empty());
        manager.store_task_access_denial(identity.clone(), "task_for_pid failed: kern_return=5");
        assert!(manager.restriction_matches(42, Some(&identity)));
        assert!(
            !manager.is_permanently_blocked(42),
            "identity-bound denial must not leak into PID-only APIs"
        );
        let mut recycled = identity.clone();
        recycled.start_usec += 1;
        assert!(!manager.restriction_matches(42, Some(&recycled)));
        assert!(!manager.is_permanently_blocked(42));
        manager.store_task_access_denial(identity.clone(), "task_for_pid failed: kern_return=5");
        let mut exec = identity.clone();
        exec.name = "different".into();
        assert!(!manager.restriction_matches(42, Some(&exec)));
        manager.store_task_access_denial(identity, "task_for_pid failed: kern_return=5");
        assert!(!manager.restriction_matches(42, None));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn task_access_denial_is_invalidated_by_same_name_exec() {
        use crate::engine::process_identity::ProcessIdentity;
        use std::io::{BufRead, BufReader, Write};
        use std::process::{Command, Stdio};
        let mut child = Command::new("/bin/sh")
            .args([
                "-c",
                "printf 'ready\\n'; read first; exec /bin/sh -c \"printf 'ready\\n'; read second\"",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut output = BufReader::new(child.stdout.take().unwrap());
        let mut ready = String::new();
        output.read_line(&mut ready).unwrap();
        let pid = child.id();
        let identity = ProcessIdentity::from_pid(pid).unwrap();
        let mut manager = super::MachQoSManager::new();
        manager.remember_task_access_denial(identity.clone(), "task_for_pid failed: kern_return=5");
        let initially_restricted = manager.task_access_restricted(pid);
        let mut input = child.stdin.take().unwrap();
        input.write_all(b"\n").unwrap();
        output.read_line(&mut ready).unwrap();
        let mut invalidated = false;
        for _ in 0..100 {
            if !manager.task_access_restricted(pid) {
                invalidated = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let current = ProcessIdentity::from_pid(pid);
        drop(input);
        child.wait().unwrap();
        assert!(initially_restricted);
        assert!(
            invalidated,
            "NOTE_EXEC must invalidate even without a name or birth-time change"
        );
        let current = current.unwrap();
        assert_eq!(
            (
                identity.pid,
                identity.start_sec,
                identity.start_usec,
                identity.name
            ),
            (
                current.pid,
                current.start_sec,
                current.start_usec,
                current.name
            )
        );
    }

    #[test]
    fn task_access_denials_are_bounded_and_survive_generic_ttl_gc() {
        use crate::engine::process_identity::ProcessIdentity;
        let mut manager = super::MachQoSManager::new();
        for pid in 1..=600 {
            manager.store_task_access_denial(
                ProcessIdentity {
                    pid,
                    start_sec: 10,
                    start_usec: 0,
                    name: "renderer".into(),
                },
                "task_for_pid failed: kern_return=5",
            );
        }
        assert_eq!(manager.task_access_denied.len(), 512);
        #[cfg(target_os = "macos")]
        {
            let mut manager = super::MachQoSManager::new();
            let pid = std::process::id();
            let identity = ProcessIdentity::from_pid(pid).unwrap();
            manager.remember_task_access_denial(identity, "task_for_pid failed: kern_return=5");
            manager.permanently_blocked_since.insert(
                pid,
                std::time::Instant::now() - std::time::Duration::from_secs(120),
            );
            manager.gc_dead_pids();
            assert!(manager.task_access_restricted(pid));
        }
    }

    #[test]
    fn app_nap_release_without_a_cache_is_not_a_confirmed_undo() {
        assert!(!super::app_nap_repeat_is_cached(false, false));
        assert!(super::app_nap_repeat_is_cached(true, true));
        assert!(!super::app_nap_repeat_is_cached(false, true));
    }

    #[test]
    fn a_cached_io_tier_is_not_a_new_mutation() {
        assert!(!super::io_tier_counts_as_mutation(Some(3), 3, true));
        assert!(super::io_tier_counts_as_mutation(None, 3, true));
        assert!(super::io_tier_counts_as_mutation(Some(0), 3, true));
        assert!(!super::io_tier_counts_as_mutation(None, 3, false));
        assert!(!super::io_tier_counts_as_mutation(Some(0), 3, false));
    }

    #[test]
    fn a_blocked_pid_keeps_a_cached_normal_tier_without_a_syscall() {
        let mut mgr = super::MachQoSManager::new();
        let pid = u32::MAX;
        mgr.current_tier.insert(
            pid,
            (
                super::SchedulingTier::Normal,
                std::time::Instant::now(),
                (9, 0),
            ),
        );
        mgr.mark_blocked(pid);
        let (outcome, disposition) = mgr.set_tier_audited(pid, super::SchedulingTier::Normal);
        assert_eq!(disposition, super::QoSAuditDisposition::Blocked);
        assert!(!outcome.mutated);
        assert_eq!(mgr.current_tier(pid), None);
        assert!(mgr.current_tier.contains_key(&pid));
    }

    #[test]
    fn old_markov_lease_cannot_erase_new_pid_birth_qos_cache() {
        let mut mgr = super::MachQoSManager::new();
        let pid = u32::MAX;
        let old = (60, 200);
        let new = (61, 300);
        mgr.current_tier.insert(
            pid,
            (
                super::SchedulingTier::Foreground,
                std::time::Instant::now(),
                new,
            ),
        );
        assert!(!mgr.remove_if_birth(pid, old));
        assert_eq!(mgr.current_tier.get(&pid).map(|v| v.2), Some(new));
        assert!(!mgr.remove_if_birth(pid, (0, 0)));
        assert_eq!(mgr.current_tier.get(&pid).map(|v| v.2), Some(new));
        assert!(mgr.remove_if_birth(pid, new));
        assert!(!mgr.current_tier.contains_key(&pid));
        assert!(!mgr.remove_if_birth(pid, new));
    }

    #[test]
    fn extended_policy_abi_contract() {
        // Fight-hunt fix (2026-06-10): clear_realtime_boost reverts via
        // THREAD_EXTENDED_POLICY timeshare=1. Pin the ABI so a refactor
        // can't silently reintroduce the zero-period TIME_CONSTRAINT
        // "reset" that XNU rejects (thread stayed RT after focus loss).
        assert_eq!(super::mach_sys::THREAD_EXTENDED_POLICY, 1);
        assert_eq!(super::mach_sys::THREAD_EXTENDED_POLICY_COUNT, 1);
    }

    #[test]
    fn task_qos_policy_count_matches_the_struct_xnu_expects() {
        // A hardcoded 1 here made task_policy_set(QOS) return
        // KERN_INVALID_ARGUMENT on every call: XNU rejects the flavor when
        // count < sizeof(task_qos_policy_data_t) / sizeof(integer_t). The
        // task port was acquired fine, so it surfaced as a silent 100%
        // fallback to nice() rather than as an error.
        assert_eq!(super::mach_sys::TASK_QOS_POLICY_COUNT, 2);
        assert_eq!(
            std::mem::size_of::<super::ffi::TaskQosPolicy>(),
            2 * std::mem::size_of::<i32>(),
            "TaskQosPolicy must stay two integers or the derived count is wrong"
        );
    }

    #[test]
    fn qos_tiers_match_the_literal_values_in_mach_task_policy_h() {
        // Transcribed from
        // MacOSX.sdk/usr/include/mach/task_policy.h `enum task_latency_qos`
        // and `enum task_throughput_qos`. The tiers are (class << 16) | (n+1),
        // not descending bytes; the earlier 0xFF..0xFA encoding failed XNU's
        // task_qos_policy_validate range check on every call.
        use super::mach_sys::*;
        assert_eq!(LATENCY_QOS_TIER_UNSPECIFIED, 0x0);
        assert_eq!(LATENCY_QOS_TIER_0, (0xFF << 16) | 1);
        assert_eq!(LATENCY_QOS_TIER_1, (0xFF << 16) | 2);
        assert_eq!(LATENCY_QOS_TIER_2, (0xFF << 16) | 3);
        assert_eq!(LATENCY_QOS_TIER_3, (0xFF << 16) | 4);
        assert_eq!(LATENCY_QOS_TIER_4, (0xFF << 16) | 5);
        assert_eq!(LATENCY_QOS_TIER_5, (0xFF << 16) | 6);

        assert_eq!(THROUGHPUT_QOS_TIER_UNSPECIFIED, 0x0);
        assert_eq!(THROUGHPUT_QOS_TIER_0, (0xFE << 16) | 1);
        assert_eq!(THROUGHPUT_QOS_TIER_1, (0xFE << 16) | 2);
        assert_eq!(THROUGHPUT_QOS_TIER_2, (0xFE << 16) | 3);
        assert_eq!(THROUGHPUT_QOS_TIER_3, (0xFE << 16) | 4);
        assert_eq!(THROUGHPUT_QOS_TIER_4, (0xFE << 16) | 5);
        assert_eq!(THROUGHPUT_QOS_TIER_5, (0xFE << 16) | 6);

        // Latency and throughput live in different classes; using one where
        // the other belongs is silently accepted by the type system.
        assert_ne!(LATENCY_QOS_TIER_0, THROUGHPUT_QOS_TIER_0);
    }

    #[test]
    fn app_napped_pids_visible_without_tier_entry() {
        // Fight-hunt fix (2026-06-10): a napped pid with NO current_tier
        // entry must still be visible to the release sweep.
        let mut mgr = MachQoSManager::new();
        let pid = std::process::id();
        mgr.app_napped.insert(pid, (1, 0));
        assert!(!mgr.current_tier.contains_key(&pid));
        assert!(
            mgr.app_napped_pids().contains(&pid),
            "nap set must be sweepable independently of tier cache"
        );
    }

    #[test]
    fn current_tier_cache_ttl_falls_through_when_stale() {
        // Fight-hunt fix (2026-06-10): a fresh same-tier hit skips the
        // syscall and leaves the cache entry intact; a STALE hit must fall
        // through to a real re-apply. We can't run task_policy_set in
        // unprivileged tests, but the fall-through is observable: the
        // apply fails (no privileges) → mark_blocked removes the cache
        // entry. A fresh skip would never touch the cache.
        let mut mgr = MachQoSManager::new();
        let pid = std::process::id(); // self — alive, but task_for_pid fails unprivileged

        // Fresh entry → same-tier call is a pure cache skip.
        mgr.current_tier.insert(
            pid,
            (
                SchedulingTier::Normal,
                std::time::Instant::now(),
                crate::engine::daemon_helpers::pid_start_time(pid),
            ),
        );
        let out = mgr.set_tier(pid, SchedulingTier::Normal);
        assert!(!out.mutated, "fresh same-tier hit must not claim mutation");
        assert!(
            mgr.current_tier.contains_key(&pid),
            "fresh skip must leave the cache entry intact"
        );

        // Backdate past TTL → same-tier call must fall through (re-apply).
        mgr.current_tier.insert(
            pid,
            (
                SchedulingTier::Normal,
                std::time::Instant::now() - CURRENT_TIER_TTL - std::time::Duration::from_secs(1),
                crate::engine::daemon_helpers::pid_start_time(pid),
            ),
        );
        let _ = mgr.set_tier(pid, SchedulingTier::Normal);
        assert!(
            !mgr.current_tier.contains_key(&pid),
            "stale hit must fall through to a real apply (observable via              the unprivileged-failure cleanup path)"
        );
    }

    #[test]
    fn physical_recovery_must_not_ack_fresh_cached_normal_without_kernel_path() {
        let pid = std::process::id();
        let birth = crate::engine::daemon_helpers::pid_start_time(pid);
        assert!(birth.0 > 0, "native current process birth required");
        let mut mgr = MachQoSManager::new();
        mgr.current_tier.insert(
            pid,
            (SchedulingTier::Normal, std::time::Instant::now(), birth),
        );
        // Ordinary hot-loop tier work is free to use its recent cache.
        let (_, ordinary) = mgr.set_tier_audited_if(pid, SchedulingTier::Normal, || false);
        assert_eq!(ordinary, QoSAuditDisposition::NoOp);
        // Undo is not. A denied policy callback or a native access failure
        // cannot be silently promoted into a verified restoration. The
        // callback refuses all writes, so this test changes no kernel policy.
        let (_, recovery) = mgr.restore_tier_audited_if(pid, SchedulingTier::Normal, || false);
        assert_ne!(recovery, QoSAuditDisposition::NoOp);
        assert_ne!(recovery, QoSAuditDisposition::Applied);
    }

    #[test]
    fn audited_set_tier_distinguishes_noop_from_policy_block() {
        let pid = std::process::id();
        let mut cached = MachQoSManager::new();
        cached.current_tier.insert(
            pid,
            (
                SchedulingTier::Background,
                std::time::Instant::now(),
                crate::engine::daemon_helpers::pid_start_time(pid),
            ),
        );
        let (_, cached_disposition) = cached.set_tier_audited(pid, SchedulingTier::Background);
        assert_eq!(cached_disposition, QoSAuditDisposition::NoOp);

        let mut blocked = MachQoSManager::new();
        blocked.mark_blocked(pid);
        let (_, blocked_disposition) = blocked.set_tier_audited(pid, SchedulingTier::Background);
        assert_eq!(blocked_disposition, QoSAuditDisposition::Blocked);
    }

    #[test]
    fn blocked_task_qos_is_not_a_successful_noop() {
        let mut manager = MachQoSManager::new();
        let pid = std::process::id();
        manager.mark_blocked(pid);
        let outcome =
            manager.set_latency_and_throughput(pid, LatencyTier::Interactive, ThroughputTier::High);
        assert!(!outcome.success);
        assert!(!outcome.mutated);
        assert_eq!(outcome.error.as_deref(), Some("protected process"));
    }

    #[test]
    fn mach_qos_diagnostics_preserve_exact_codes_by_stage() {
        let diagnostics = MachQoSDiagnostics {
            task_for_pid: Some(0),
            thread_enumeration: Some(5),
            thread_latency_policy_set: None,
            thread_throughput_policy_set: None,
            terminal: MachQoSTerminal::ThreadEnumerationFailed,
        };

        assert_eq!(diagnostics.code_for(MachQoSStage::TaskForPid), Some(0));
        assert_eq!(
            diagnostics.code_for(MachQoSStage::ThreadEnumeration),
            Some(5)
        );
        assert_eq!(
            diagnostics.code_for(MachQoSStage::ThreadLatencyPolicySet),
            None
        );
        assert_eq!(
            diagnostics.failed_stage(),
            Some(MachQoSStage::ThreadEnumeration)
        );
        assert!(diagnostics.compact().contains("task_threads=5"));
    }

    #[test]
    fn task_port_authority_denials_are_restrictions_not_kernel_errors() {
        for code in [
            mach_sys::KERN_PROTECTION_FAILURE,
            mach_sys::KERN_FAILURE,
            mach_sys::KERN_NO_ACCESS,
        ] {
            assert_eq!(
                classify_mach_failure(MachQoSStage::TaskForPid, code),
                MachQoSFailureKind::Restricted
            );
        }
        assert_eq!(
            classify_mach_failure(
                MachQoSStage::ThreadLatencyPolicySet,
                mach_sys::KERN_INVALID_ARGUMENT
            ),
            MachQoSFailureKind::InvalidRequest
        );
        assert_eq!(
            classify_mach_failure(MachQoSStage::ThreadEnumeration, 999),
            MachQoSFailureKind::KernelError
        );
    }

    #[test]
    fn a_mach_restriction_keeps_a_permission_errno() {
        assert_eq!(
            super::mach_error_errno(&format!(
                "task_for_pid failed: kern_return={}",
                mach_sys::KERN_PROTECTION_FAILURE
            )),
            libc::EPERM
        );
        assert_eq!(
            super::mach_error_errno(&format!(
                "task_for_pid failed: kern_return={}",
                mach_sys::KERN_FAILURE
            )),
            libc::EPERM
        );
        assert_eq!(
            super::mach_error_errno(&format!(
                "task_policy_set failed: kern_return={}",
                mach_sys::KERN_NO_ACCESS
            )),
            libc::EPERM
        );
        assert_eq!(
            super::mach_error_errno(&format!(
                "task_policy_set failed: kern_return={}",
                mach_sys::KERN_FAILURE
            )),
            0
        );
        assert_eq!(
            super::mach_error_errno("task_policy_set failed: kern_return=10"),
            0
        );
        assert_eq!(super::mach_error_errno("Mach tier apply failed"), 0);
    }

    #[test]
    fn denied_task_port_never_claims_thread_stages_or_mutation() {
        let outcome = ThreadQoSOutcome::from_diagnostics(MachQoSDiagnostics {
            task_for_pid: Some(mach_sys::KERN_NO_ACCESS),
            terminal: MachQoSTerminal::TaskAccessFailed,
            ..MachQoSDiagnostics::default()
        });

        assert!(!outcome.mutated);
        assert_eq!(outcome.diagnostics.thread_enumeration, None);
        assert_eq!(outcome.diagnostics.thread_latency_policy_set, None);
        assert_eq!(outcome.diagnostics.thread_throughput_policy_set, None);
        assert_eq!(outcome.failure_kind(), Some(MachQoSFailureKind::Restricted));
        assert!(outcome
            .diagnostics
            .compact()
            .contains("task_threads=not-run"));
    }

    #[test]
    fn partial_thread_policy_application_is_reported_as_a_real_mutation() {
        let outcome = ThreadQoSOutcome::from_diagnostics(MachQoSDiagnostics {
            task_for_pid: Some(mach_sys::KERN_SUCCESS),
            thread_enumeration: Some(mach_sys::KERN_SUCCESS),
            thread_latency_policy_set: Some(mach_sys::KERN_SUCCESS),
            thread_throughput_policy_set: Some(mach_sys::KERN_PROTECTION_FAILURE),
            terminal: MachQoSTerminal::PolicySetCompleted,
        });

        assert!(outcome.mutated);
        assert!(outcome.partial);
        assert_eq!(outcome.applied_policies, 1);
        assert_eq!(outcome.failure_kind(), Some(MachQoSFailureKind::Restricted));
    }

    #[test]
    fn r18_thread_policy_must_not_write_without_exact_durable_undo() {
        assert!(!thread_qos_policy_write_precondition(false, false));
        assert!(!thread_qos_policy_write_precondition(true, false));
        assert!(!thread_qos_policy_write_precondition(false, true));
        assert!(thread_qos_policy_write_precondition(true, true));
    }

    #[test]
    fn r19_xnu_native_thread_qos_flavors_must_not_alias_background_policy() {
        // Verified against the installed MacOSX.sdk mach/thread_policy.h:
        // 4=affinity, 5=background, 7=latency QoS, 8=throughput QoS.
        // A misplaced throughput flavor would call THREAD_BACKGROUND_POLICY
        // with a throughput tier and could mutate an unrelated XNU policy.
        assert_eq!(mach_sys::THREAD_AFFINITY_POLICY, 4);
        assert_eq!(mach_sys::THREAD_LATENCY_QOS_POLICY, 7);
        assert_eq!(mach_sys::THREAD_THROUGHPUT_QOS_POLICY, 8);
        assert_ne!(mach_sys::THREAD_THROUGHPUT_QOS_POLICY, 5);
        assert_eq!(mach_sys::THREAD_LATENCY_QOS_POLICY_COUNT, 1);
        assert_eq!(mach_sys::THREAD_THROUGHPUT_QOS_POLICY_COUNT, 1);
    }

    #[test]
    fn r19_physical_thread_policy_snapshot_never_confers_unrelated_owner_or_default_undo() {
        let mut receipt = NativeThreadPolicySnapshot {
            pid: 411,
            start_sec: 900,
            start_usec: 52,
            thread_id: 71,
            latency: NativeThreadPolicyValue {
                value: 11,
                is_default: false,
            },
            throughput: NativeThreadPolicyValue {
                value: 22,
                is_default: false,
            },
            affinity: NativeThreadPolicyValue {
                value: 33,
                is_default: false,
            },
        };
        assert!(receipt.belongs_to(411, (900, 52), 71));
        assert!(
            receipt.has_exact_explicit_prior(),
            "a strictly explicit baseline is representable without granting write authority"
        );
        assert!(!receipt.belongs_to(412, (900, 52), 71), "foreign PID");
        assert!(
            !receipt.belongs_to(411, (901, 52), 71),
            "recycled PID birth"
        );
        assert!(
            !receipt.belongs_to(411, (900, 52), 72),
            "different native thread"
        );
        assert!(
            !receipt.belongs_to(411, (0, 0), 71),
            "missing native process birth"
        );
        receipt.latency.is_default = true;
        assert!(
            !receipt.has_exact_explicit_prior(),
            "XNU default numeric tier is not an exact undo baseline"
        );
        let snapshot = serde_json::to_string(&receipt).expect("serialize read-only source state");
        let replay: NativeThreadPolicySnapshot =
            serde_json::from_str(&snapshot).expect("replay source state");
        assert!(replay.belongs_to(411, (900, 52), 71));
        assert!(
            !replay.has_exact_explicit_prior(),
            "restart cannot promote default policy to explicit prior"
        );
    }

    #[test]
    fn r19_independent_thread_qos_readback_requires_both_native_policy_values() {
        let (latency, throughput) = thread_qos_tier_values(ThreadTier::Utility);
        let mut observed = NativeThreadPolicySnapshot {
            pid: 433,
            start_sec: 988,
            start_usec: 27,
            thread_id: 991,
            latency: NativeThreadPolicyValue {
                value: latency,
                is_default: false,
            },
            throughput: NativeThreadPolicyValue {
                value: throughput,
                is_default: false,
            },
            affinity: NativeThreadPolicyValue {
                value: 0,
                is_default: true,
            },
        };
        assert!(observed.matches_requested_qos(433, (988, 27), 991, ThreadTier::Utility));
        assert!(!observed.matches_requested_qos(433, (988, 28), 991, ThreadTier::Utility));
        assert!(!observed.matches_requested_qos(433, (988, 27), 992, ThreadTier::Utility));
        observed.throughput.value = 5; // XNU THREAD_BACKGROUND_POLICY is not throughput.
        assert!(!observed.matches_requested_qos(433, (988, 27), 991, ThreadTier::Utility));
        observed.throughput.value = throughput;
        observed.latency.is_default = true;
        assert!(!observed.matches_requested_qos(433, (988, 27), 991, ThreadTier::Utility));
        for requested in [
            ThreadTier::Interactive,
            ThreadTier::Utility,
            ThreadTier::Background,
        ] {
            let (l, t) = thread_qos_tier_values(requested);
            observed.latency = NativeThreadPolicyValue {
                value: l,
                is_default: false,
            };
            observed.throughput = NativeThreadPolicyValue {
                value: t,
                is_default: false,
            };
            assert!(observed.matches_requested_qos(433, (988, 27), 991, requested));
        }
    }

    #[test]
    fn r19_blocked_thread_affinity_is_not_reported_as_successful_physical_write() {
        let mut manager = MachQoSManager::new();
        let pid = 9_000_071;
        manager.mark_blocked(pid);
        assert!(
            !manager.set_thread_affinity_for_birth(pid, 42, 1, (900, 19)),
            "blocked task port has no thread_policy_set and cannot report a physical affinity mutation"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn r19_live_thread_native_readback_never_mutates_and_requires_same_kernel_id() {
        let pid = std::process::id();
        let birth = crate::engine::daemon_helpers::pid_start_time(pid);
        assert!(birth.0 != 0);
        let threads = MachQoSManager::enumerate_threads_unlocked(pid);
        assert!(MachQoSManager::native_thread_policy_snapshot_for_birth(pid, 0, birth).is_none());
        let Some(native_thread_id) =
            threads.and_then(|threads| threads.first().map(|thread| thread.thread_id))
        else {
            // task_for_pid may legitimately be denied on a hardened host.
            return;
        };
        assert!(MachQoSManager::native_thread_policy_snapshot_for_birth(
            pid,
            native_thread_id,
            (birth.0 + 1, birth.1)
        )
        .is_none());
        if let Some(readback) =
            MachQoSManager::native_thread_policy_snapshot_for_birth(pid, native_thread_id, birth)
        {
            assert!(readback.belongs_to(pid, birth, native_thread_id));
            assert!(!readback.belongs_to(pid, birth, native_thread_id.wrapping_add(1)));
            // A physical READ is not a durable WAL. The r18 actuator gate
            // remains false and no thread_policy_set is invoked by this test.
            assert!(!thread_qos_policy_write_precondition(true, false));
        }
    }

    #[test]
    fn r18_affinity_also_needs_its_own_durable_undo_even_when_qos_is_blocked() {
        assert!(!thread_affinity_write_precondition(false, false));
        assert!(!thread_affinity_write_precondition(true, false));
        assert!(!thread_affinity_write_precondition(false, true));
        assert!(thread_affinity_write_precondition(true, true));
    }

    #[test]
    fn r18_replayed_legacy_thread_syscall_receipt_never_acquires_new_ack_or_undo() {
        let old = ThreadQoSOutcome::from_diagnostics(MachQoSDiagnostics {
            task_for_pid: Some(mach_sys::KERN_SUCCESS),
            thread_enumeration: Some(mach_sys::KERN_SUCCESS),
            thread_latency_policy_set: Some(mach_sys::KERN_SUCCESS),
            thread_throughput_policy_set: Some(mach_sys::KERN_SUCCESS),
            terminal: MachQoSTerminal::PolicySetCompleted,
        });
        let mut saved = serde_json::to_value(&old).expect("serialize old receipt");
        let saved = saved.as_object_mut().expect("receipt map");
        saved.remove("native_readback_verified");
        saved.remove("durable_undo_present");
        let restored: ThreadQoSOutcome =
            serde_json::from_value(serde_json::Value::Object(saved.clone()))
                .expect("backward-compatible historical receipt");
        assert!(
            restored.mutated,
            "historical syscall was reported as accepted"
        );
        assert!(!restored.applied_credit_authorized(), "replay cannot upgrade old syscall success into independent native ACK and durable undo");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn r18_live_self_thread_identity_never_enters_unbacked_mach_policy_set() {
        let pid = std::process::id();
        let birth = crate::engine::daemon_helpers::pid_start_time(pid);
        assert!(birth.0 > 0, "test process has native identity");
        let manager = MachQoSManager::new();
        let Some(thread_id) = manager
            .enumerate_threads(pid)
            .and_then(|threads| threads.first().map(|thread| thread.thread_id))
        else {
            // Entitlements can legitimately deny even a read-only task-port
            // probe. No Mach policy write occurs in this branch.
            return;
        };
        let outcome = manager.set_thread_qos_for_birth(pid, thread_id, ThreadTier::Utility, birth);
        assert_eq!(
            outcome.diagnostics.terminal,
            MachQoSTerminal::UndoNotDurable
        );
        assert!(!outcome.mutated);
        assert!(!outcome.applied_credit_authorized());
        assert_eq!(outcome.diagnostics.thread_latency_policy_set, None);
        assert_eq!(outcome.diagnostics.thread_throughput_policy_set, None);
        let stale = manager.set_thread_qos_for_birth(
            pid,
            thread_id,
            ThreadTier::Utility,
            (birth.0.saturating_add(1), birth.1),
        );
        assert!(!stale.mutated);
        assert!(!stale.applied_credit_authorized());
    }

    #[test]
    fn legacy_thread_qos_contract_keeps_known_blocks_as_silent_success() {
        let outcome = ThreadQoSOutcome::from_diagnostics(MachQoSDiagnostics {
            terminal: MachQoSTerminal::PermanentlyBlocked,
            ..MachQoSDiagnostics::default()
        });

        assert!(!outcome.mutated);
        assert!(outcome.legacy_success());
    }

    #[test]
    fn stored_thread_receipt_is_bound_to_the_exact_request() {
        let mut manager = MachQoSManager::new();
        let pid = 8_811_771;
        manager.mark_blocked(pid);
        let generation = manager.thread_qos_generation().wrapping_add(1);

        let outcome = manager.set_thread_qos_audited(pid, 3, ThreadTier::Interactive);

        assert_eq!(
            outcome.diagnostics.terminal,
            MachQoSTerminal::PermanentlyBlocked
        );
        assert!(manager
            .thread_qos_outcome_for(generation, pid, 3, ThreadTier::Interactive)
            .is_some());
        assert!(manager
            .thread_qos_outcome_for(generation, pid, 4, ThreadTier::Interactive)
            .is_none());
        assert!(manager
            .thread_qos_outcome_for(generation, pid, 3, ThreadTier::Background)
            .is_none());
        assert!(manager
            .thread_qos_outcome_for(generation.wrapping_add(1), pid, 3, ThreadTier::Interactive)
            .is_none());
    }

    use super::*;

    #[test]
    fn affinity_constants_match_apple_abi() {
        // THREAD_AFFINITY_POLICY = 4 per Apple <mach/thread_policy.h>.
        assert_eq!(mach_sys::THREAD_AFFINITY_POLICY, 4);
        assert_eq!(mach_sys::THREAD_AFFINITY_POLICY_COUNT, 1);
        assert_eq!(mach_sys::AFFINITY_TAG_NONE, 0);
        // Legacy aliases remain distinct for persisted-action compatibility.
        // They are affinity groups, not hardware P/E cluster identifiers.
        assert_ne!(mach_sys::AFFINITY_TAG_P_CLUSTER, 0);
        assert_ne!(mach_sys::AFFINITY_TAG_E_CLUSTER, 0);
        assert_ne!(
            mach_sys::AFFINITY_TAG_P_CLUSTER,
            mach_sys::AFFINITY_TAG_E_CLUSTER,
            "legacy affinity aliases must remain distinct"
        );
    }

    #[test]
    fn affinity_policy_struct_size() {
        // ThreadAffinityPolicy is a single u32 affinity_tag; Apple ABI is 4 bytes.
        assert_eq!(
            std::mem::size_of::<ffi::ThreadAffinityPolicy>(),
            std::mem::size_of::<u32>()
        );
    }

    #[test]
    fn affinity_helper_blocks_known_pids() {
        // permanently_blocked PIDs (e.g., system processes that reject task_for_pid)
        // must refuse the FFI call AND refuse to manufacture an Applied ACK.
        // The historical "silent success" returned true for no mutation;
        // r19 intentionally changes this public bool to truthful fail-closed.
        let mut mgr = MachQoSManager::new();
        mgr.permanently_blocked.insert(0); // PID 0 is kernel_task — always blocked
        assert!(mgr.is_permanently_blocked(0));
        assert!(!mgr.is_permanently_blocked(1));
        assert!(
            !mgr.set_thread_affinity_tag(0, 0, mach_sys::AFFINITY_TAG_P_CLUSTER),
            "blocked PID may not report an XNU affinity mutation that never ran"
        );
    }

    #[test]
    fn enumerate_no_crash() {
        // Should return an empty Vec without root, but never panic.
        let tasks = enumerate_all_tasks();
        // On CI / non-root: empty. On root macOS: contains our PID.
        let _ = tasks.len();
    }

    #[test]
    fn enumerate_returns_self_pid() {
        let tasks = enumerate_all_tasks();
        if !tasks.is_empty() {
            let my_pid = std::process::id() as i32;
            let found = tasks.iter().any(|&(_, pid)| pid == my_pid);
            assert!(found, "our own PID should be in the task list");
            // Clean up task ports.
            #[cfg(target_os = "macos")]
            for &(task, _) in &tasks {
                unsafe {
                    ffi::mach_port_deallocate(ffi::mach_task_self(), task);
                }
            }
        }
    }

    #[test]
    fn with_all_tasks_no_leak() {
        // Call with_all_tasks multiple times — should not leak ports.
        for _ in 0..5 {
            let mut count = 0u32;
            with_all_tasks(|_task, _pid| {
                count += 1;
            });
            let _ = count;
        }
    }

    /// Verify ThreadBasicInfo is exactly 40 bytes to match kernel ABI.
    ///
    /// The kernel's THREAD_BASIC_INFO_COUNT = 10 (in units of natural_t = i32 = 4 bytes),
    /// so the struct must be 10 × 4 = 40 bytes.
    #[test]
    #[cfg(target_os = "macos")]
    fn thread_basic_info_is_40_bytes() {
        assert_eq!(
            std::mem::size_of::<ffi::ThreadBasicInfo>(),
            40,
            "ThreadBasicInfo must be 40 bytes to match kernel THREAD_BASIC_INFO_COUNT=10"
        );
    }

    #[test]
    fn short_lived_threads_do_not_accumulate_in_a_live_process() {
        let mut mgr = MachQoSManager::new();
        for n in 1..=1024 {
            let round = mgr.begin_thread_scan();
            mgr.analyze_scoped_threads(77, &[mk_thread(n, 1, 0, false)], Some((round, (1, 1))));
            assert!(mgr.prev_thread_cpu.len() <= 17);
        }
    }

    #[test]
    fn stable_thread_lookup_survives_reordering_and_refuses_departure() {
        let ports = [17, 19, 23];
        let identity = |port| match port {
            17 => Some(9000000001),
            19 => None,
            _ => Some(9000000002),
        };
        assert_eq!(find_thread(&ports, 9000000002, identity), Some(23));
        assert_eq!(find_thread(&[23, 17], 9000000002, identity), Some(23));
        assert_eq!(find_thread(&[19, 17], 9000000002, identity), None);
        assert_eq!(find_thread(&ports, 0, identity), None);
    }

    /// Verify THREAD_BASIC_INFO_COUNT is exactly 10 (natural_t units).
    #[test]
    fn thread_basic_info_count_is_10() {
        assert_eq!(
            mach_sys::THREAD_BASIC_INFO_COUNT,
            10,
            "THREAD_BASIC_INFO_COUNT must equal 10 to match the kernel ABI"
        );
    }

    // ── analyze_threads: ThreadPattern classification ─────────────────
    // These tests exercise the pure classification logic without FFI.
    // analyze_threads populates hot/cold vecs only when prev_thread_cpu
    // has a prior entry for the (pid, thread_id) key — so "Saturated"
    // and "IoBound" cases need two calls (first seeds deltas).

    fn mk_thread(idx: u32, cpu_us: u64, cpu_raw: i32, running: bool) -> ThreadSnapshot {
        ThreadSnapshot {
            thread_id: idx.into(),
            user_time_us: cpu_us,
            system_time_us: 0,
            cpu_usage_raw: cpu_raw,
            run_state: if running {
                mach_sys::TH_STATE_RUNNING
            } else {
                mach_sys::TH_STATE_WAITING
            },
        }
    }

    #[test]
    fn analyze_empty_returns_normal() {
        let mut m = MachQoSManager::new();
        let a = m.analyze_threads(1, &[]);
        assert_eq!(a.pattern, ThreadPattern::Normal);
        assert_eq!(a.thread_count, 0);
        assert_eq!(a.active_count, 0);
        assert!(a.hot.is_empty() && a.cold.is_empty());
    }

    #[test]
    fn analyze_runaway_one_hot_rest_waiting() {
        // 1 thread at >80% (raw=900), 3 waiting with low raw → Runaway.
        // Does NOT require delta seeding: Runaway condition only reads raw + run_state.
        let mut m = MachQoSManager::new();
        let threads = vec![
            mk_thread(0, 100_000, 900, true), // very hot
            mk_thread(1, 0, 0, false),        // waiting
            mk_thread(2, 0, 0, false),        // waiting
            mk_thread(3, 0, 0, false),        // waiting
        ];
        let a = m.analyze_threads(42, &threads);
        assert_eq!(a.pattern, ThreadPattern::Runaway);
        assert_eq!(a.thread_count, 4);
        assert_eq!(a.active_count, 1);
    }

    #[test]
    fn analyze_saturated_most_hot() {
        // All 4 threads hot → Saturated. Needs delta seeding (first call
        // establishes baseline, second call sees delta > 50ms).
        let mut m = MachQoSManager::new();
        let baseline: Vec<_> = (0..4).map(|i| mk_thread(i, 0, 0, true)).collect();
        let _ = m.analyze_threads(7, &baseline);
        let hot: Vec<_> = (0..4).map(|i| mk_thread(i, 200_000, 100, true)).collect(); // +200ms delta each
        let a = m.analyze_threads(7, &hot);
        assert_eq!(a.pattern, ThreadPattern::Saturated);
        assert_eq!(a.hot.len(), 4);
        assert_eq!(a.active_count, 4);
    }

    #[test]
    fn analyze_iobound_most_cold() {
        // 5 threads, all waiting with cpu_raw < 5 → IoBound.
        let mut m = MachQoSManager::new();
        let baseline: Vec<_> = (0..5).map(|i| mk_thread(i, 0, 0, false)).collect();
        let _ = m.analyze_threads(9, &baseline);
        let cold: Vec<_> = (0..5).map(|i| mk_thread(i, 100, 1, false)).collect();
        let a = m.analyze_threads(9, &cold);
        assert_eq!(a.pattern, ThreadPattern::IoBound);
        assert!(a.cold.len() >= 4, "expected ≥4 cold, got {}", a.cold.len());
        assert_eq!(a.active_count, 0);
    }

    #[test]
    fn analyze_normal_mixed_not_classified() {
        // 4 threads: 1 hot, 1 cold, 2 in-between → neither runaway
        // (needs 1 very_hot + ≥75% waiting) nor saturated/iobound → Normal.
        let mut m = MachQoSManager::new();
        let baseline = vec![
            mk_thread(0, 0, 0, true),
            mk_thread(1, 0, 0, true),
            mk_thread(2, 0, 0, false),
            mk_thread(3, 0, 0, false),
        ];
        let _ = m.analyze_threads(11, &baseline);
        let mixed = vec![
            mk_thread(0, 100_000, 60, true), // hot
            mk_thread(1, 10_000, 20, true),  // not hot, not cold
            mk_thread(2, 200, 10, false),    // not cold (raw≥5)
            mk_thread(3, 50, 1, false),      // cold
        ];
        let a = m.analyze_threads(11, &mixed);
        assert_eq!(a.pattern, ThreadPattern::Normal);
    }

    #[test]
    fn analyze_invariant_hot_cold_disjoint() {
        // hot and cold sets must never overlap (classifications are exclusive).
        let mut m = MachQoSManager::new();
        let baseline: Vec<_> = (0..6).map(|i| mk_thread(i, 0, 0, true)).collect();
        let _ = m.analyze_threads(13, &baseline);
        let next = vec![
            mk_thread(0, 100_000, 100, true),
            mk_thread(1, 100, 1, false),
            mk_thread(2, 50_000, 60, true),
            mk_thread(3, 200, 2, false),
            mk_thread(4, 10, 0, false),
            mk_thread(5, 0, 0, false),
        ];
        let a = m.analyze_threads(13, &next);
        for h in &a.hot {
            assert!(
                !a.cold.contains(h),
                "thread {h} appears in both hot and cold"
            );
        }
    }

    #[test]
    fn analyze_single_thread_is_normal() {
        // thread_count < 2 → Normal regardless of state.
        let mut m = MachQoSManager::new();
        let t = vec![mk_thread(0, 500_000, 999, true)];
        let a = m.analyze_threads(99, &t);
        assert_eq!(a.pattern, ThreadPattern::Normal);
        assert_eq!(a.thread_count, 1);
    }

    #[test]
    fn classify_threads_matches_analyze() {
        // classify_threads is a thin wrapper — results must align with analyze_threads.
        let mut m = MachQoSManager::new();
        let baseline: Vec<_> = (0..3).map(|i| mk_thread(i, 0, 0, true)).collect();
        let _ = m.analyze_threads(21, &baseline);
        let next = vec![
            mk_thread(0, 200_000, 100, true),
            mk_thread(1, 0, 0, false),
            mk_thread(2, 0, 1, false),
        ];
        let a = m.analyze_threads(21, &next);
        let (hot, cold) = m.classify_threads(21, &next);
        assert_eq!(hot, a.hot);
        assert_eq!(cold, a.cold);
    }
}

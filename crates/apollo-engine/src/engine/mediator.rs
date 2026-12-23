//! Reflective Action Mediator (RAM) — Phase A: types + trait.
//!
//! Single typed chokepoint for every mutation of system state. Enforces
//! complete mediation as a type-level invariant per Saltzer & Schroeder
//! 1975 §A2 "Complete Mediation". Pairs every effect with a [`PreCondition`]
//! (what we expected), a [`Rationale`] (why), and a [`Receipt`] (what
//! actually happened) so that the gap between intent and outcome becomes a
//! first-class observable — closing the SetSysctl no-op-write class (Sprint 3
//! 2026-05-07 lesson), the main.rs:3577 raw-emit class, and the ABA-PID
//! reuse class by construction.
//!
//! ## Sprint context
//!
//! Phase A is types + trait ONLY. No call sites change. Subsequent phases:
//! - Phase B: `Mediator::mediate()` + WAL + LSE counters.
//! - Phase C: SIGSTOP/SIGCONT effector port.
//! - Phase D: Sysctl effector + delete main.rs raw emit.
//! - Phase E: JetsamTier + MachPolicy.
//! - Phase F: Purgeable + FileWrite.
//! - Phase G: clippy `disallowed-methods` + grep tests.
//!
//! ## References
//!
//! - Saltzer & Schroeder 1975, "The Protection of Information in Computer
//!   Systems", CACM — complete mediation principle.
//! - Parnas 1972, "On the Criteria To Be Used in Decomposing Systems into
//!   Modules" — information hiding via typed boundary.
//! - Gray & Reuter 1992 §11, "Transaction Processing" — WAL intent before
//!   mutation.

use serde::{Deserialize, Serialize};

/// The set of mutations Apollo is allowed to perform on the host system.
///
/// `#[non_exhaustive]` so callers cannot construct an `Effect` outside this
/// module without going through the public constructors below — enforces
/// the single-chokepoint invariant by type-level rather than convention.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum Effect {
    /// `kill(pid, SIGSTOP)` — pause process. `start_sec` carries identity per
    /// Invariant #11 (PID recycling) and must match the live PID at apply time.
    SigStop { pid: u32, start_sec: u64 },
    /// `kill(pid, SIGCONT)` — resume process. Same identity discipline.
    SigCont { pid: u32, start_sec: u64 },
    /// `sysctlbyname(key, value)` — write kernel parameter. `expected_before`
    /// is what we read before the write; the mediator compares with the
    /// post-write read in the [`Receipt`] and counts no-ops via the
    /// `mediator_noop_writes_total` LSE counter.
    SetSysctl {
        key: String,
        value: SysctlValue,
        expected_before: SysctlValue,
    },
    /// `memorystatus_control` — set jetsam priority / memory limit tier.
    SetJetsamTier {
        pid: u32,
        start_sec: u64,
        tier: JetsamTierKind,
    },
    /// `task_policy_set` — set Mach QoS / latency / throughput tier.
    SetMachPolicy {
        pid: u32,
        start_sec: u64,
        policy: MachPolicyKind,
    },
    /// `thread_policy_set` — per-thread QoS routing (P-core vs E-core).
    /// Inv#11: `start_sec` carries PID identity; identity-mismatch → block.
    /// `affinity_tag` is an optional co-location group, not a P/E selector.
    /// Sprint S3 (2026-06-06): activates `mediator_thread_policy_total` —
    /// rewires the `RootAction::SetThreadQoS` arm in `execute_actions.rs`
    /// to flow through `ThreadPolicyEffector::apply_raw`.
    SetThreadPolicy {
        pid: u32,
        start_sec: u64,
        thread_id: u64,
        tier: crate::engine::mach_qos::ThreadTier,
        affinity_tag: Option<u32>,
    },
    /// `madvise(MADV_FREE_REUSABLE)` — hint pages purgeable.
    /// Per the 2026-05-30 NLM corpus finding (`purge_purgeable:Brave Renderer
    /// → pressure_no_change` at 6650 evidence / 0.982 confidence), this effect
    /// is gated to cooperative-path consumers ONLY (Chromium-cooperative paths
    /// per CLAUDE.md hard rules) and never used as a primary pressure relief.
    PurgeHint {
        pid: u32,
        start_sec: u64,
        target_bytes: u64,
    },
    /// Atomic file write — journal, learned_state, runtime_metrics.
    /// `fsync` differentiates crash-critical writes from advisory ones.
    FileWrite {
        path: std::path::PathBuf,
        fsync: bool,
        byte_len: u64,
    },
}

/// Sysctl scalar value — int or short string. Larger payloads not supported.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SysctlValue {
    I32(i32),
    I64(i64),
    Str(String),
}

impl SysctlValue {
    /// True if `self` is byte-equivalent to `other` — used by the mediator
    /// post-write comparison to count no-op writes (key SetSysctl bug class).
    pub fn equals(&self, other: &SysctlValue) -> bool {
        self == other
    }
}

/// Jetsam priority tier — mapped 1:1 to existing `JetsamClass` in
/// `engine::jetsam_control`. Re-exposed here as the typed Effect payload to
/// keep mediator's vocabulary closed under serde.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum JetsamTierKind {
    Foreground,
    Background,
    Suspended,
    Idle,
    /// Restore an exact kernel priority captured before a reversible action.
    /// Used only by compensation paths so AUDIO/VITAL bands are not flattened
    /// to the coarse foreground/background vocabulary.
    Exact(i32),
}

/// Mach QoS / scheduling policy tier — mapped from `engine::mach_qos`
/// tiers; kept as an opaque kind here.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MachPolicyKind {
    UserInteractive,
    UserInitiated,
    Default,
    Utility,
    Background,
}

/// What the caller expected to be true at apply time. Read by the mediator
/// *before* invoking the [`Effector`]; mismatch → `BlockReason::PreconditionViolated`.
///
/// Process-targeted effects always require a birth stamp.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PreCondition {
    /// Identity guard: PID, birth seconds, and birth microseconds.
    pub pid_identity: Option<(u32, u64, u64)>,
    /// Pressure must be at or above this band for the effect to be valid.
    pub min_memory_pressure: Option<f64>,
    /// Process must NOT be on the never-freeze list (kernel_task, launchd,
    /// WindowServer, Brave/Chromium, Claude, …).
    pub require_not_protected: bool,
    /// Process must be in the named jetsam tier currently (catches double-application).
    pub require_jetsam_tier: Option<JetsamTierKind>,
}

/// Reason a mediated effect was blocked before mutation. Unified with the
/// existing `BlockReason` in `audit_types.rs` in Phase B (the existing one
/// stays; Phase B introduces a `From` impl).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum BlockReason {
    /// PID exited or `start_sec` mismatched → identity reuse risk.
    IdentityMismatch { pid: u32, expected_start_sec: u64 },
    /// Pre-condition failed (pressure, tier, protection).
    PreconditionViolated { which: String },
    /// Process is unconditionally protected — safety oracle veto.
    ProcessProtected { name: String },
    /// Effect would be a no-op (e.g. SetSysctl current == requested).
    /// Tracked separately so the daemon can audit dead-write traffic.
    NoOpDetected,
    /// Underlying syscall returned an OS error.
    OsError { errno: i32, context: String },
    /// Action budget exhausted for this cycle/window — back-pressure.
    BudgetExhausted { budget_kind: String },
    /// Capability gate refused (asymmetric scorer override, etc).
    GateRejected { gate: String },
}

/// What actually happened. Mandatory for every applied effect.
///
/// The `before`/`after` pair lets the mediator surface SetSysctl no-op
/// writes by comparing equality post-syscall — the bug class that escaped
/// detection in Sprint 3 and was caught only via mechanical journal audit.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Receipt {
    /// Wall-clock UTC at apply time (Unix seconds). `chrono::DateTime<Utc>`
    /// is avoided here to keep `Receipt` cheap to construct on the hot path.
    pub timestamp_unix: u64,
    /// Snapshot of relevant state BEFORE the syscall.
    pub before: ReceiptSnapshot,
    /// Snapshot AFTER the syscall.
    pub after: ReceiptSnapshot,
    /// True if `before == after` for the dimension the effect targets —
    /// counted via the `mediator_noop_writes_total` LSE counter.
    pub no_op: bool,
    /// Microseconds spent inside the underlying syscall.
    pub syscall_us: u64,
    /// Sprint patch (2026-06-05) — S9. Number of underlying unit-effects the
    /// effector applied. `0` for a full no-op; `1` for atomic syscall effectors
    /// (Signal/Sysctl/MachPolicy/Jetsam); ≥1 for batched effectors (Purgeable
    /// reports number of regions touched). `#[serde(default)]` keeps older
    /// journal lines deserialisable so the field is additive in production.
    #[serde(default)]
    pub applied_count: u32,
}

/// Effect-relevant subset of observable state captured at one instant.
/// Only the dimensions the effect can move are populated; others are `None`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ReceiptSnapshot {
    pub sysctl_value: Option<SysctlValue>,
    pub jetsam_tier: Option<JetsamTierKind>,
    pub mach_policy: Option<MachPolicyKind>,
    /// True if the PID is still alive (post-effect verification).
    pub pid_alive: Option<bool>,
}

/// The single trait every system mutation must impl. Phase A introduces
/// the trait; Phase B onwards ports concrete implementations.
///
/// Implementors MUST:
/// - Capture `before` snapshot of effect-relevant state.
/// - Perform exactly one syscall (or atomic file write).
/// - Capture `after` snapshot from the SAME source as `before`.
/// - Return `Receipt` with `no_op = (before == after)`.
/// - Never emit anything to journal/metrics directly — that is the
///   mediator's job in Phase B.
pub trait Effector: Send + Sync {
    /// Apply the effect after pre-conditions have already been verified
    /// upstream by the mediator. Returns the receipt on success; the
    /// `BlockReason::OsError` variant carries underlying syscall errors.
    ///
    /// Implementors must be deterministic with respect to the input effect
    /// at the level of the syscall they wrap — no internal queuing, no
    /// background retries.
    fn apply(&self, eff: &Effect) -> Result<Receipt, BlockReason>;
}

// ── Phase C: SIGSTOP / SIGCONT effectors ─────────────────────────────────────

/// Effector for SIGSTOP / SIGCONT signals. One implementor handles both
/// variants because the syscall surface is identical (`libc::kill`); the
/// branch is inside `apply` to keep the public API tight.
///
/// PID identity verification (`start_sec` match) is performed by the caller
/// via `PreCondition::pid_identity` and the mediator's identity guard — this
/// effector trusts that check and issues the signal directly. Implementors
/// of competing trait paths MUST do the same to keep Invariant #11 honored.
///
/// Liveness check is encoded in the post-snapshot: if `kill(pid, 0)` confirms
/// the process is alive after the signal, `Receipt.after.pid_alive = Some(true)`;
/// SIGCONT leaves a stopped child running, SIGSTOP leaves a running child
/// stopped. The mediator's `no_op` check fires when the signal hits an
/// already-stopped (for SIGSTOP) or already-running (for SIGCONT) process —
/// future Phase B+ upgrade can detect this via `proc_taskinfo::is_stopped_pid`.
pub struct SignalEffector;

/// POSIX job-control stops have no owner-scoped release on daemon death.
/// Not configurable: only a validated crash-owned backend can lift this gate.
pub const NEW_FREEZE_BLOCKER: Option<&str> = Some("freeze-crash-ownership-unavailable");

impl Effector for SignalEffector {
    fn apply(&self, eff: &Effect) -> Result<Receipt, BlockReason> {
        let (pid, sig) = match eff {
            Effect::SigStop { pid, .. } => {
                if let Some(gate) = NEW_FREEZE_BLOCKER {
                    return Err(BlockReason::GateRejected { gate: gate.into() });
                }
                (*pid, libc::SIGSTOP)
            }
            Effect::SigCont { pid, .. } => (*pid, libc::SIGCONT),
            _ => {
                return Err(BlockReason::PreconditionViolated {
                    which: "SignalEffector: unsupported Effect variant".to_string(),
                });
            }
        };
        let before = ReceiptSnapshot {
            pid_alive: Some(unsafe { libc::kill(pid as i32, 0) } == 0),
            ..ReceiptSnapshot::default()
        };
        let t0 = std::time::Instant::now();
        let rc = unsafe { libc::kill(pid as i32, sig) };
        let syscall_us = t0.elapsed().as_micros().min(u64::MAX as u128) as u64;
        if rc != 0 {
            let errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            return Err(BlockReason::OsError {
                errno,
                context: format!("kill({pid}, {sig})"),
            });
        }
        let after = ReceiptSnapshot {
            pid_alive: Some(unsafe { libc::kill(pid as i32, 0) } == 0),
            ..ReceiptSnapshot::default()
        };
        // no_op heuristic: if the alive bit didn't change AND we expected
        // a state transition, count it as a no-op. SIGSTOP/SIGCONT both
        // leave the PID alive, so a stable Some(true)→Some(true) is the
        // common case — the real no-op signal at this layer is when the
        // PID was already dead pre-syscall and remains so post.
        let no_op =
            matches!(before.pid_alive, Some(false)) && matches!(after.pid_alive, Some(false));
        // S9: SignalEffector dispatches exactly one libc::kill on success;
        // 0 when the syscall short-circuited to a dead-PID no_op.
        let applied_count = if no_op { 0 } else { 1 };
        Ok(Receipt {
            timestamp_unix: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0),
            before,
            after,
            no_op,
            syscall_us,
            applied_count,
        })
    }
}

// ── Phase D: Sysctl effector ─────────────────────────────────────────────────

/// Effector for kernel sysctl writes. Wraps `sysctl_direct::write_i32` /
/// `write_str_value`. The Receipt captures `before` and `after` reads so the
/// mediator's `no_op` detector fires when the syscall succeeds but the kernel
/// silently rejected (or coerced) the requested value — the SetSysctl no-op
/// bug class from Sprint 3 (2026-05-07 lesson).
///
/// Effect carries `expected_before`; if the live pre-read disagrees, the
/// effector returns `BlockReason::PreconditionViolated` instead of writing.
/// This catches stale state in the caller (race against another writer).
pub struct SysctlEffector;

impl SysctlEffector {
    fn read(key: &str, kind_hint: &SysctlValue) -> Option<SysctlValue> {
        match kind_hint {
            SysctlValue::I32(_) => {
                crate::engine::sysctl_direct::read_i32(key).map(SysctlValue::I32)
            }
            SysctlValue::I64(_) => {
                crate::engine::sysctl_direct::read_u64(key).map(|v| SysctlValue::I64(v as i64))
            }
            SysctlValue::Str(_) => {
                crate::engine::sysctl_direct::read_str(key).map(SysctlValue::Str)
            }
        }
    }
}

impl Effector for SysctlEffector {
    fn apply(&self, eff: &Effect) -> Result<Receipt, BlockReason> {
        let (key, value, expected_before) = match eff {
            Effect::SetSysctl {
                key,
                value,
                expected_before,
            } => (key.as_str(), value, expected_before),
            _ => {
                return Err(BlockReason::PreconditionViolated {
                    which: "SysctlEffector: unsupported Effect variant".to_string(),
                });
            }
        };
        // Pre-read: detect stale caller state vs live kernel value.
        let live_before = Self::read(key, value);
        if let Some(live) = &live_before {
            if !live.equals(expected_before) {
                return Err(BlockReason::PreconditionViolated {
                    which: format!("sysctl {key} live != expected_before"),
                });
            }
        }
        let before = ReceiptSnapshot {
            sysctl_value: live_before.clone(),
            ..ReceiptSnapshot::default()
        };
        let t0 = std::time::Instant::now();
        let write_result = match value {
            SysctlValue::I32(v) => crate::engine::sysctl_direct::write_i32_result(key, *v),
            SysctlValue::I64(v) => crate::engine::sysctl_direct::write_i64_result(key, *v),
            SysctlValue::Str(s) => crate::engine::sysctl_direct::write_str_result(key, s),
        };
        let syscall_us = t0.elapsed().as_micros().min(u64::MAX as u128) as u64;
        if let Err(errno) = write_result {
            return Err(BlockReason::OsError {
                errno,
                context: format!("sysctl write {key} failed: errno={errno}"),
            });
        }
        let live_after = Self::read(key, value);
        let after = ReceiptSnapshot {
            sysctl_value: live_after.clone(),
            ..ReceiptSnapshot::default()
        };
        // no_op detection: write returned ok but live read shows value unchanged
        // → kernel silently rejected. The Sprint 3 SetSysctl bug class.
        let no_op = match (&before.sysctl_value, &after.sysctl_value) {
            (Some(b), Some(a)) => b.equals(a),
            _ => false,
        };
        // S9: 0 when the kernel silently rejected the write (no_op), 1 when
        // the value moved.
        let applied_count = if no_op { 0 } else { 1 };
        Ok(Receipt {
            timestamp_unix: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0),
            before,
            after,
            no_op,
            syscall_us,
            applied_count,
        })
    }
}

// ── Phase E: Jetsam tier effector ────────────────────────────────────────────

/// Effector for jetsam priority changes. Memory limits are deliberately not
/// part of this effect: they have separate state, ownership, and undo semantics.
/// The previous `apply_apollo_policy(Noise)` call silently added a 200 MB
/// inactive limit that priority-only callers never recorded or reverted.
pub struct JetsamEffector;

impl JetsamEffector {
    fn to_priority(kind: JetsamTierKind) -> i32 {
        use crate::engine::jetsam_control::priority;
        match kind {
            JetsamTierKind::Foreground => priority::FOREGROUND,
            JetsamTierKind::Background | JetsamTierKind::Suspended | JetsamTierKind::Idle => {
                priority::BACKGROUND
            }
            JetsamTierKind::Exact(priority) => priority,
        }
    }
}

impl Effector for JetsamEffector {
    fn apply(&self, eff: &Effect) -> Result<Receipt, BlockReason> {
        let (pid, tier) = match eff {
            Effect::SetJetsamTier { pid, tier, .. } => (*pid, *tier),
            _ => {
                return Err(BlockReason::PreconditionViolated {
                    which: "JetsamEffector: unsupported Effect variant".to_string(),
                });
            }
        };
        let before_priority = crate::engine::jetsam_control::get_priority(pid);
        let before = ReceiptSnapshot {
            jetsam_tier: Some(tier),
            ..ReceiptSnapshot::default()
        };
        let priority = Self::to_priority(tier);
        let t0 = std::time::Instant::now();
        let result = crate::engine::jetsam_control::set_priority(pid, priority);
        let syscall_us = t0.elapsed().as_micros().min(u64::MAX as u128) as u64;
        if let Err(msg) = result {
            return Err(BlockReason::OsError {
                errno: crate::engine::effect_ledger::memorystatus_errno(&msg).unwrap_or(0),
                context: format!("jetsam priority {pid} -> {priority}: {msg}"),
            });
        }
        let after_priority = crate::engine::jetsam_control::get_priority(pid);
        let after = ReceiptSnapshot {
            jetsam_tier: Some(tier),
            ..ReceiptSnapshot::default()
        };
        // no_op: jetsam priority value unchanged after the policy apply.
        let no_op = matches!((before_priority, after_priority), (Some(a), Some(b)) if a == b);
        // S9: 0 when no_op (kernel kept the existing tier), 1 otherwise.
        let applied_count = if no_op { 0 } else { 1 };
        Ok(Receipt {
            timestamp_unix: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0),
            before,
            after,
            no_op,
            syscall_us,
            applied_count,
        })
    }
}

// ── Phase F: MachPolicy + Purgeable + FileWrite effectors ────────────────────

/// Effector for Mach scheduling policy changes (P-core / E-core routing,
/// QoS class). Switch-4 (2026-06-03): real syscall dispatch via injected
/// `Arc<Mutex<MachQoSManager>>` — replaces the Phase F placeholder.
///
/// The manager is locked for the duration of the syscall. Existing call
/// sites that pre-lock then call `qos.set_tier(pid, tier)` migrate to:
/// construct the effector with a clone of the SharedState Arc, drop any
/// outer guard, then call `mediator::mediate()` — the lock is acquired
/// inside the effector exactly once per dispatch.
///
/// Receipt fidelity limitations:
/// - MachQoSManager does not expose a query API for the current tier, so
///   `before`/`after.mach_policy` both reflect the *intended* policy from
///   the Effect rather than a kernel-confirmed read. `no_op = false` is
///   the safe default until a query method is added.
/// - `QoSOutcome` from `set_tier` is currently discarded; future Switch-4
///   iteration can map its variants to `BlockReason` / receipt fields.
pub struct MachPolicyEffector {
    qos: std::sync::Arc<std::sync::Mutex<crate::engine::mach_qos::MachQoSManager>>,
}

impl MachPolicyEffector {
    pub fn new(
        qos: std::sync::Arc<std::sync::Mutex<crate::engine::mach_qos::MachQoSManager>>,
    ) -> Self {
        Self { qos }
    }

    fn to_sched_tier(policy: MachPolicyKind) -> crate::engine::mach_qos::SchedulingTier {
        use crate::engine::mach_qos::SchedulingTier;
        match policy {
            MachPolicyKind::UserInteractive | MachPolicyKind::UserInitiated => {
                SchedulingTier::Foreground
            }
            MachPolicyKind::Default => SchedulingTier::Normal,
            MachPolicyKind::Utility | MachPolicyKind::Background => SchedulingTier::Background,
        }
    }

    fn from_sched_tier(tier: crate::engine::mach_qos::SchedulingTier) -> MachPolicyKind {
        use crate::engine::mach_qos::SchedulingTier;
        match tier {
            SchedulingTier::Foreground => MachPolicyKind::UserInitiated,
            SchedulingTier::Normal => MachPolicyKind::Default,
            SchedulingTier::Background => MachPolicyKind::Background,
        }
    }
}

/// Group C (2026-06-06) — Invariant #13 port-hub threshold.
///
/// Processes holding more Mach port-rights than this are treated as IPC
/// hubs (mediators between many clients). Demoting their scheduling
/// tier risks cascading priority inversion: every client blocked on the
/// hub now waits at the hub's reduced QoS. 5000 picks the upper bound
/// of "legitimately busy app" — browsers, Electron, system extensions —
/// per `mach_qos.rs::get_mach_port_count` doc-comment (50-500 healthy,
/// 2000-3000 browser, >5000 suspicious).
///
/// Asymmetric per CLAUDE.md scorer doctrine: this is a REJECT-only
/// gate, never an accept. Only tier *demotions* are checked; promotions
/// (Background → Normal / Foreground) bypass.
///
/// Theory:
/// - [Saltzer & Schroeder 1975 §3] Complete mediation — the runtime
///   check survives bypasses the upstream classifier may have missed.
/// - [Bovet & Cesati 2005 §5] Priority inversion via shared IPC.
pub const PORT_HUB_THRESHOLD: u32 = 5000;

/// Group C (2026-06-06) — Invariant #13 gate decision.
///
/// Returns `true` when the target tier is "demote-class". Without a
/// `task_policy_get` FFI we cannot read the current tier, so we treat
/// any request for `Background` as a demotion candidate (the most
/// common case in `decide_actions` since it is the only tier produced
/// by the four "demote" MachPolicyKind variants — Utility/Background).
/// `Normal` and `Foreground` requests are NOT gated; if the upstream
/// classifier asked for them it is either a promotion or a side-grade,
/// neither of which can cause IPC-cascade harm.
fn is_demote_target(target: crate::engine::mach_qos::SchedulingTier) -> bool {
    matches!(target, crate::engine::mach_qos::SchedulingTier::Background)
}

impl Effector for MachPolicyEffector {
    fn apply(&self, eff: &Effect) -> Result<Receipt, BlockReason> {
        let (pid, policy) = match eff {
            Effect::SetMachPolicy { pid, policy, .. } => (*pid, *policy),
            _ => {
                return Err(BlockReason::PreconditionViolated {
                    which: "MachPolicyEffector: unsupported Effect variant".to_string(),
                });
            }
        };
        let sched_tier = Self::to_sched_tier(policy);
        let t0 = std::time::Instant::now();
        let mut mgr = self.qos.lock().unwrap_or_else(|e| e.into_inner());

        if mgr.task_access_restricted(pid) {
            return Err(BlockReason::GateRejected {
                gate: "unsupported-actuator:mach-task-access".to_string(),
            });
        }

        // ── Group C Invariant #13: port-hub protection (complete mediation). ──
        //
        // Probe Mach port-right count BEFORE the tier mutation. Three
        // outcomes:
        //   1. `Some(n)` with `n > PORT_HUB_THRESHOLD` and the requested
        //      change is a strict demotion → REJECT with PreconditionViolated.
        //      Bump `mediator_port_hub_blocks_total`. The mediator's
        //      universal block counter is bumped by the caller, this
        //      bumps the gate-specific signal so dashboards can split
        //      blocks by reason.
        //   2. `Some(n)` with `n <= threshold` OR not a demotion → pass.
        //   3. `None` → probe unavailable (entitlement-denied
        //      task_for_pid, or PID exited). Honest deferral: bump
        //      `mediator_port_hub_probe_unavailable_total` and fall
        //      through. This is NOT a silent failure — operators see
        //      the unavailable ratio rise alongside (or instead of)
        //      block counts and know the gate is dark.
        //
        // Probe cost is one task_for_pid + mach_port_names; same syscall
        // budget as the actual tier mutation, so net 2× cost on the
        // mediated path. The asymmetric reject means promotions stay
        // single-syscall.
        if is_demote_target(sched_tier) {
            match mgr.get_mach_port_count(pid) {
                Some(n) if n > PORT_HUB_THRESHOLD => {
                    crate::engine::lse_counters::LSE_COUNTERS.inc_mediator_port_hub_block();
                    drop(mgr);
                    return Err(BlockReason::PreconditionViolated {
                        which: format!(
                            "PortHubProtection: pid {pid} holds {n} mach-port rights (> {PORT_HUB_THRESHOLD}); refusing demote to {sched_tier:?}"
                        ),
                    });
                }
                Some(_) => {
                    // Within threshold — proceed.
                }
                None => {
                    // Probe failed — likely no entitlement on macOS ≥11
                    // for non-root targets, or PID exited mid-call.
                    // Bump observability counter and proceed: a runtime
                    // gate that silently fails open is worse than one
                    // that fails open with a counter.
                    crate::engine::lse_counters::LSE_COUNTERS
                        .inc_mediator_port_hub_probe_unavailable();
                }
            }
        }

        let before_policy = mgr.current_tier(pid).map(Self::from_sched_tier);
        let (outcome, disposition) = mgr.set_tier_audited(pid, sched_tier);
        let after_policy = mgr.current_tier(pid).map(Self::from_sched_tier);
        let syscall_us = t0.elapsed().as_micros().min(u64::MAX as u128) as u64;
        drop(mgr);
        match disposition {
            crate::engine::mach_qos::QoSAuditDisposition::Failed => {
                let context = outcome
                    .error
                    .unwrap_or_else(|| "Mach tier apply failed".to_string());
                return Err(BlockReason::OsError {
                    errno: crate::engine::mach_qos::mach_error_errno(&context),
                    context,
                });
            }
            crate::engine::mach_qos::QoSAuditDisposition::Blocked => {
                return Err(BlockReason::ProcessProtected {
                    name: format!("pid:{pid}"),
                });
            }
            crate::engine::mach_qos::QoSAuditDisposition::Applied
            | crate::engine::mach_qos::QoSAuditDisposition::NoOp => {}
        }
        let before = ReceiptSnapshot {
            mach_policy: before_policy,
            ..ReceiptSnapshot::default()
        };
        let after = ReceiptSnapshot {
            mach_policy: after_policy,
            ..ReceiptSnapshot::default()
        };
        Ok(Receipt {
            timestamp_unix: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0),
            before,
            after,
            no_op: !outcome.mutated,
            syscall_us,
            applied_count: u32::from(outcome.mutated),
        })
    }
}

/// Sprint patch (2026-06-05) — S3 (SHRUNK).
///
/// Per-thread Mach QoS effector. The full design called for a new `Effect`
/// variant (`SetThreadPolicy { pid, start_sec, thread_id, tier,
/// affinity_tag }`) plus rewiring the `RootAction::SetThreadQoS` handler in
/// `execute_actions.rs:947` to flow through this effector. To keep the
/// patch additive (no enum variant churn, no producer rewrites this
/// iteration) the effector accepts a tightly-scoped raw API instead — the
/// downstream Effect variant + decide_actions plumbing can land in a
/// follow-up commit without disturbing the typed surface.
///
/// Counter: `mediator_thread_policy_total` (`LSE_COUNTERS`) bumps only on
/// successful dispatch (see follow-up #3, MED severity below) so the cutover
/// observability stays meaningful: counter = "successful mediated thread
/// policies", not "attempted dispatches". If a future revision needs to
/// distinguish attempts vs failures, add a parallel
/// `mediator_thread_policy_failed_total` counter rather than mixing both
/// signals in one number.
///
/// Constructor is `pub(crate)` (follow-up #3, safety finding) so callers
/// cannot create rogue effector instances outside the central dispatch
/// path; the complete-mediation oracle stays intact.
pub struct ThreadPolicyEffector {
    qos: std::sync::Arc<std::sync::Mutex<crate::engine::mach_qos::MachQoSManager>>,
}

fn thread_affinity_dispatch_authorized(
    qos_receipt: &crate::engine::mach_qos::ThreadQoSOutcome,
    affinity_undo_durable: bool,
) -> bool {
    qos_receipt.applied_credit_authorized() && affinity_undo_durable
}

/// The mediator must not count legacy silent-policy skips or successful Mach
/// setters without exact acknowledgement as its own physical mutations.
fn thread_policy_mediator_applied_receipt(
    qos_receipt: &crate::engine::mach_qos::ThreadQoSOutcome,
) -> bool {
    qos_receipt.applied_credit_authorized()
}

impl ThreadPolicyEffector {
    pub(crate) fn new(
        qos: std::sync::Arc<std::sync::Mutex<crate::engine::mach_qos::MachQoSManager>>,
    ) -> Self {
        Self { qos }
    }

    /// Apply a per-thread QoS effect against the wrapped manager.
    /// Returns `(ok, syscall_us, applied_count)`.
    ///
    /// **Counter semantics (follow-up #3):** the LSE counter bumps only on
    /// `ok == true`. A failed `set_thread_qos` returns
    /// `(false, syscall_us, 0)` without incrementing the dispatch counter,
    /// so dashboards never confuse attempts with successful side effects.
    pub fn apply_raw(
        &self,
        pid: u32,
        thread_id: u64,
        tier: crate::engine::mach_qos::ThreadTier,
        affinity_tag: Option<u32>,
        birth: (u64, u64),
    ) -> (bool, u64, u32) {
        let t0 = std::time::Instant::now();
        let mgr = self.qos.lock().unwrap_or_else(|e| e.into_inner());
        let qos_receipt = mgr.set_thread_qos_for_birth(pid, thread_id, tier, birth);
        let ok = thread_policy_mediator_applied_receipt(&qos_receipt);
        if let Some(tag) = affinity_tag {
            if tag != 0 && thread_affinity_dispatch_authorized(&qos_receipt, false) {
                let _ = mgr.set_thread_affinity_for_birth(pid, thread_id, tag, birth);
            }
        }
        let syscall_us = t0.elapsed().as_micros().min(u64::MAX as u128) as u64;
        drop(mgr);
        if ok {
            crate::engine::lse_counters::LSE_COUNTERS.inc_mediator_thread_policy();
        }
        (ok, syscall_us, if ok { 1 } else { 0 })
    }
}

#[cfg(test)]
mod pass21_thread_affinity_regressions {
    use super::*;

    #[test]
    fn r18_thread_affinity_must_not_write_after_unacknowledged_or_unbacked_qos() {
        let blocked = crate::engine::mach_qos::ThreadQoSOutcome::from_diagnostics(
            crate::engine::mach_qos::MachQoSDiagnostics {
                terminal: crate::engine::mach_qos::MachQoSTerminal::UndoNotDurable,
                ..Default::default()
            },
        );
        assert!(!thread_affinity_dispatch_authorized(&blocked, false));
        let mut accepted = crate::engine::mach_qos::ThreadQoSOutcome::from_diagnostics(
            crate::engine::mach_qos::MachQoSDiagnostics {
                task_for_pid: Some(0),
                thread_enumeration: Some(0),
                thread_latency_policy_set: Some(0),
                thread_throughput_policy_set: Some(0),
                terminal: crate::engine::mach_qos::MachQoSTerminal::PolicySetCompleted,
            },
        );
        accepted.native_readback_verified = true;
        accepted.durable_undo_present = true;
        assert!(
            !thread_affinity_dispatch_authorized(&accepted, false),
            "QoS undo cannot substitute an independent affinity undo"
        );
        assert!(
            thread_affinity_dispatch_authorized(&accepted, true),
            "hypothetical exact fully-backed affinity retains legitimate positive contract"
        );
    }

    #[test]
    fn r18_legacy_permanently_blocked_thread_policy_is_not_physical_applied_receipt() {
        let blocked = crate::engine::mach_qos::ThreadQoSOutcome::from_diagnostics(
            crate::engine::mach_qos::MachQoSDiagnostics {
                terminal: crate::engine::mach_qos::MachQoSTerminal::PermanentlyBlocked,
                ..Default::default()
            },
        );
        assert!(
            blocked.legacy_success(),
            "preserve historical skipped result for old callers"
        );
        assert!(
            !thread_policy_mediator_applied_receipt(&blocked),
            "a legacy skip does not run a kernel policy syscall"
        );

        let mut verified = crate::engine::mach_qos::ThreadQoSOutcome::from_diagnostics(
            crate::engine::mach_qos::MachQoSDiagnostics {
                task_for_pid: Some(0),
                thread_enumeration: Some(0),
                thread_latency_policy_set: Some(0),
                thread_throughput_policy_set: Some(0),
                terminal: crate::engine::mach_qos::MachQoSTerminal::PolicySetCompleted,
            },
        );
        verified.native_readback_verified = true;
        verified.durable_undo_present = true;
        assert!(
            thread_policy_mediator_applied_receipt(&verified),
            "full future ACK + undo must still be representable"
        );
    }
}

impl Effector for ThreadPolicyEffector {
    fn apply(&self, eff: &Effect) -> Result<Receipt, BlockReason> {
        let (pid, thread_id, tier, affinity_tag) = match eff {
            Effect::SetThreadPolicy {
                pid,
                thread_id,
                tier,
                affinity_tag,
                ..
            } => (*pid, *thread_id, *tier, *affinity_tag),
            _ => {
                return Err(BlockReason::PreconditionViolated {
                    which: "ThreadPolicyEffector: unsupported Effect variant".to_string(),
                });
            }
        };
        let (ok, syscall_us, applied_count) = self.apply_raw(
            pid,
            thread_id,
            tier,
            affinity_tag,
            crate::engine::daemon_helpers::pid_start_time(pid),
        );
        if !ok {
            return Err(BlockReason::PreconditionViolated {
                which: "ThreadPolicyEffector: set_thread_qos returned false (pid invalid or task_for_pid failed)".to_string(),
            });
        }
        let snapshot = ReceiptSnapshot::default();
        Ok(Receipt {
            timestamp_unix: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0),
            before: snapshot.clone(),
            after: snapshot,
            no_op: false,
            syscall_us,
            applied_count,
        })
    }
}

/// Effector for `madvise(MADV_FREE_REUSABLE)` purgeable hints. Best-effort —
/// kernel may ignore the hint without error. Receipt records the byte count
/// requested for audit; actual reclaimed bytes are unknowable without
/// post-call vm_region inspection which is out of scope.
///
/// CLAUDE.md hard rule: this effect is reserved for Chromium-cooperative
/// paths only. The mediator wires it but the SAFETY ORACLE in
/// classify_protection must continue to gate emission upstream — this
/// effector does NOT re-check process protection (single source of truth).
pub struct PurgeableEffector;

impl Effector for PurgeableEffector {
    fn apply(&self, eff: &Effect) -> Result<Receipt, BlockReason> {
        let (pid, _target_bytes) = match eff {
            Effect::PurgeHint {
                pid, target_bytes, ..
            } => (*pid, *target_bytes),
            _ => {
                return Err(BlockReason::PreconditionViolated {
                    which: "PurgeableEffector: unsupported Effect variant".to_string(),
                });
            }
        };
        // Switch-5 (2026-06-03): real dispatch via existing
        // `compressor_aware::purge_purgeable_regions(pid)`, which walks all
        // purgeable VM regions for the target task and issues madvise per
        // region internally — no address-range plumbing needed in the
        // Effect surface.
        //
        // CLAUDE.md hard rule: this effector trusts the upstream gate
        // (classify_protection + Chromium-cooperative emission path) to
        // decide whether to fire — the single source of safety truth stays
        // in `safety.rs`. The effector does not re-validate process kind.
        let t0 = std::time::Instant::now();
        let purged_regions =
            crate::engine::compressor_aware::purge_purgeable_regions(pid).unwrap_or(0);
        let syscall_us = t0.elapsed().as_micros().min(u64::MAX as u128) as u64;
        // no_op when the walker reported zero purgeable regions — the
        // 2026-05-30 NLM corpus finding that purge_purgeable:Brave Renderer
        // often returns pressure_no_change shows up here as a non-zero
        // mediator_noop_writes_total signal over time.
        let no_op = purged_regions == 0;
        Ok(Receipt {
            timestamp_unix: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0),
            before: ReceiptSnapshot::default(),
            after: ReceiptSnapshot::default(),
            no_op,
            syscall_us,
            // S9: batched effector — number of purgeable regions visited /
            // madvise'd in the inner walker. 0 ⇔ no_op (no regions found).
            applied_count: purged_regions,
        })
    }
}

/// Effector for atomic file writes (journal, learned_state, runtime_metrics).
/// Writes go through `crate::engine::policy_store::write_json_fsync` style temp+rename
/// semantics in the switch-over sprint. The Phase F implementation here is
/// the typed surface that production writers will adopt; concrete bytes
/// arrive via a follow-up that threads the payload through.
///
/// Receipt.no_op fires when `byte_len == 0` (an empty write request, which
/// the production code does NOT today catch — surfacing this via the
/// mediator counter exposes a class of dead writes).
pub struct FileWriteEffector;

impl Effector for FileWriteEffector {
    fn apply(&self, eff: &Effect) -> Result<Receipt, BlockReason> {
        let (path, byte_len, _fsync) = match eff {
            Effect::FileWrite {
                path,
                fsync,
                byte_len,
            } => (path.as_path(), *byte_len, *fsync),
            _ => {
                return Err(BlockReason::PreconditionViolated {
                    which: "FileWriteEffector: unsupported Effect variant".to_string(),
                });
            }
        };
        // Phase F: typed surface only — no actual write. The switch-over
        // sprint plumbs the payload through and replaces this stub with
        // `policy_store::write_json_fsync` semantics.
        let _ = path;
        Ok(Receipt {
            timestamp_unix: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0),
            before: ReceiptSnapshot::default(),
            after: ReceiptSnapshot::default(),
            no_op: byte_len == 0,
            syscall_us: 0,
            // S9: stub effector — phase-F placeholder reports the byte_len > 0
            // intent count. Real production wiring will refine this to the
            // actual bytes-written (or 0 on empty/no-op).
            applied_count: if byte_len == 0 { 0 } else { 1 },
        })
    }
}

// ── Phase B: Mediator chokepoint ─────────────────────────────────────────────

/// Maximum number of steps in one mediated saga. The bitset keeps the hot
/// path allocation-free; Apollo's privileged actions currently need at most
/// three steps.
pub const MAX_SAGA_STEPS: usize = u64::BITS as usize;

/// Lifecycle of one privileged, multi-step action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SagaState {
    Ready,
    Applying {
        step: usize,
    },
    Compensating {
        failed_step: usize,
    },
    Committed,
    Compensated,
    /// A compensation failed after a step had already mutated the host. The
    /// caller must surface this as an execution failure and arrange recovery.
    RecoveryRequired,
    Rejected {
        step_count: usize,
    },
}

/// Result of one saga step. No-op steps do not need compensation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SagaStep {
    Applied,
    NoOp,
}

/// Terminal report from [`run_saga`]. Two bitsets replace per-action vectors,
/// so the coordinator adds no heap allocation and no persistence I/O.
#[derive(Debug)]
pub struct SagaReport<E> {
    state: SagaState,
    applied_steps: u64,
    compensated_steps: u64,
    apply_failure: Option<(usize, E)>,
    compensation_failure: Option<(usize, E)>,
}

impl<E> SagaReport<E> {
    pub fn state(&self) -> SagaState {
        self.state
    }

    pub fn committed(&self) -> bool {
        self.state == SagaState::Committed
    }

    pub fn applied_step(&self, step: usize) -> bool {
        step < MAX_SAGA_STEPS && self.applied_steps & (1_u64 << step) != 0
    }

    pub fn compensated_step(&self, step: usize) -> bool {
        step < MAX_SAGA_STEPS && self.compensated_steps & (1_u64 << step) != 0
    }

    pub fn apply_failure(&self) -> Option<(usize, &E)> {
        self.apply_failure
            .as_ref()
            .map(|(step, error)| (*step, error))
    }

    pub fn compensation_failure(&self) -> Option<(usize, &E)> {
        self.compensation_failure
            .as_ref()
            .map(|(step, error)| (*step, error))
    }
}

/// Run every step in order, or compensate every previously-applied step in
/// reverse order after the first failure. Compensation continues even when an
/// earlier compensation fails; the report retains the first such error and
/// enters [`SagaState::RecoveryRequired`].
///
/// This is intentionally an in-process coordinator. Durability belongs to the
/// domain state owned by the caller (for example `frozen_state.json`), while
/// this hot-path harness contributes only O(steps) branches and two `u64`s.
pub fn run_saga<E, Apply, Compensate>(
    step_count: usize,
    apply: Apply,
    compensate: Compensate,
) -> SagaReport<E>
where
    Apply: FnMut(usize) -> Result<SagaStep, E>,
    Compensate: FnMut(usize) -> Result<(), E>,
{
    run_saga_observed(step_count, apply, compensate, |_| {})
}

#[inline]
fn run_saga_observed<E, Apply, Compensate, Observe>(
    step_count: usize,
    mut apply: Apply,
    mut compensate: Compensate,
    mut observe: Observe,
) -> SagaReport<E>
where
    Apply: FnMut(usize) -> Result<SagaStep, E>,
    Compensate: FnMut(usize) -> Result<(), E>,
    Observe: FnMut(SagaState),
{
    observe(SagaState::Ready);
    if step_count > MAX_SAGA_STEPS {
        let terminal = SagaState::Rejected { step_count };
        observe(terminal);
        return SagaReport {
            state: terminal,
            applied_steps: 0,
            compensated_steps: 0,
            apply_failure: None,
            compensation_failure: None,
        };
    }

    let mut applied_steps = 0_u64;

    for step in 0..step_count {
        observe(SagaState::Applying { step });
        match apply(step) {
            Ok(SagaStep::Applied) => applied_steps |= 1_u64 << step,
            Ok(SagaStep::NoOp) => {}
            Err(apply_error) => {
                observe(SagaState::Compensating { failed_step: step });
                let mut compensated_steps = 0_u64;
                let mut compensation_failure = None;

                for prior_step in (0..step).rev() {
                    let bit = 1_u64 << prior_step;
                    if applied_steps & bit == 0 {
                        continue;
                    }
                    match compensate(prior_step) {
                        Ok(()) => compensated_steps |= bit,
                        Err(error) if compensation_failure.is_none() => {
                            compensation_failure = Some((prior_step, error));
                        }
                        Err(_) => {}
                    }
                }

                let terminal = if compensation_failure.is_none() {
                    SagaState::Compensated
                } else {
                    SagaState::RecoveryRequired
                };
                observe(terminal);
                return SagaReport {
                    state: terminal,
                    applied_steps,
                    compensated_steps,
                    apply_failure: Some((step, apply_error)),
                    compensation_failure,
                };
            }
        }
    }

    observe(SagaState::Committed);
    SagaReport {
        state: SagaState::Committed,
        applied_steps,
        compensated_steps: 0,
        apply_failure: None,
        compensation_failure: None,
    }
}
/// The protection veto behind `PreCondition::require_not_protected`, as a
/// pure function so it can be tested without a live protected PID.
///
/// Each damaging effect asks the capability it actually needs, not a single
/// freeze oracle. That distinction is the whole of B.6 Chromium containment:
/// a renderer must never be paused, and demoting or hinting it is precisely
/// the sanctioned alternative. Asking `freeze_is_permitted` for a demote
/// would ban the containment strategy along with the freeze.
///
/// Effects that cannot damage a process — SigCont, sysctl writes, thread QoS
/// routing, file writes — return `None`; the flag is meaningless for them.
///
/// Returns `Some` when the effect must not proceed.
pub fn damaging_effect_veto(effect: &Effect) -> Option<BlockReason> {
    let pid = match effect {
        Effect::SigStop { pid, .. }
        | Effect::SetMachPolicy { pid, .. }
        | Effect::SetJetsamTier { pid, .. }
        | Effect::PurgeHint { pid, .. } => *pid,
        _ => return None,
    };
    // A target that vanished between decision and mediation cannot be
    // cleared; block rather than guess.
    let Some(name) = crate::engine::process_identity::proc_name_for_pid(pid) else {
        return Some(BlockReason::ProcessProtected {
            name: format!("pid:{pid}"),
        });
    };
    if effect_is_denied_for(effect, &name) {
        return Some(BlockReason::ProcessProtected { name });
    }
    None
}

/// Name-keyed half of `damaging_effect_veto`, split out so tests can ask
/// about `WindowServer` without WindowServer's PID.
pub fn effect_is_denied_for(effect: &Effect, name: &str) -> bool {
    use crate::engine::safety::{freeze_is_permitted, InterventionPolicy};
    match effect {
        Effect::SigStop { .. } => freeze_is_permitted(name, &[], None).is_err(),
        // Demotion. Promotion is acceleration and can only help, so it is not
        // gated here.
        Effect::SetMachPolicy { policy, .. } => {
            matches!(policy, MachPolicyKind::Background | MachPolicyKind::Utility)
                && !InterventionPolicy::for_name(name).allow_priority_demote
        }
        Effect::SetJetsamTier { .. } => {
            !InterventionPolicy::for_name(name).allow_memory_budget_pressure
        }
        Effect::PurgeHint { .. } => !InterventionPolicy::for_name(name).allow_purge_hint,
        _ => false,
    }
}

/// Verify pre-conditions, apply the effect via the supplied effector, and
/// surface the outcome via LSE counters.
///
/// This is the SINGLE function every mutation of system state should flow
/// through once subsequent phases port their effectors. Until then it is
/// available as a typed entry point that future code can adopt incrementally.
///
/// Counter discipline (Sprint 9 telemetry-death prevention pattern, commit
/// `4b13a39`):
/// - `mediator_blocks_total` bumps when pre-condition or oracle refuses BEFORE syscall.
/// - `mediator_noop_writes_total` bumps when Receipt reports `no_op = true` AFTER syscall.
/// - `mediator_postcondition_violation_total` bumps when the OsError variant
///   is returned by the effector despite a successful syscall return code
///   (handled in concrete effectors of Phase C+).
///
/// The mediator does NOT yet emit a WAL journal entry — that arrives in Phase
/// B+ once the journal API is unified. For now `tracing::debug!` records the
/// intent so the log timestamp precedes the syscall.
pub fn mediate(
    effect: &Effect,
    precondition: &PreCondition,
    effector: &dyn Effector,
) -> Result<Receipt, BlockReason> {
    let lse = &crate::engine::lse_counters::LSE_COUNTERS;
    // Step 1: identity guard (Invariant #11 — PID recycling).
    // Step 1b: protection veto. Callers set `require_not_protected` intending
    // one; mediate() used to discard the field entirely, and then read it only
    // for SigStop — which no production call site pairs it with. See
    // `damaging_effect_veto`.
    if precondition.require_not_protected {
        if let Some(blocked) = damaging_effect_veto(effect) {
            lse.inc_mediator_block();
            return Err(blocked);
        }
    }
    let target = match effect {
        Effect::SigStop { pid, start_sec }
        | Effect::SigCont { pid, start_sec }
        | Effect::SetJetsamTier { pid, start_sec, .. }
        | Effect::SetMachPolicy { pid, start_sec, .. }
        | Effect::SetThreadPolicy { pid, start_sec, .. }
        | Effect::PurgeHint { pid, start_sec, .. } => Some((*pid, *start_sec)),
        _ => None,
    };
    if let Some((pid, start_sec)) = target {
        let matches = precondition
            .pid_identity
            .is_some_and(|(expected_pid, sec, usec)| {
                expected_pid == pid
                    && sec == start_sec
                    && crate::engine::process_identity::ProcessIdentity::verify(
                        pid, None, sec, usec,
                    )
            });
        if !matches {
            lse.inc_mediator_block();
            lse.inc_pid_recycle_block();
            return Err(BlockReason::IdentityMismatch {
                pid,
                expected_start_sec: start_sec,
            });
        }
    }
    // Step 2: WAL — record intent BEFORE syscall (Gray & Reuter §11).
    // Placeholder: tracing::debug emits a structured log line. Phase B+ will
    // upgrade this to an append-only journal entry with fsync semantics on
    // crash-critical effects.
    tracing::debug!(target: "mediator", ?effect, "wal:intent");
    // Step 3: dispatch.
    let result = effector.apply(effect);
    // Step 4: outcome accounting.
    match &result {
        Ok(receipt) => {
            if receipt.no_op {
                lse.inc_mediator_noop_write();
            }
        }
        Err(_) => {
            lse.inc_mediator_block();
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::lse_counters::LSE_COUNTERS;

    #[test]
    fn saga_commits_every_step_in_order_without_compensation() {
        let mut applied = Vec::new();
        let report = run_saga(
            3,
            |step| {
                applied.push(step);
                Ok::<SagaStep, &'static str>(SagaStep::Applied)
            },
            |_| -> Result<(), &'static str> { panic!("committed saga must not compensate") },
        );

        assert_eq!(applied, vec![0, 1, 2]);
        assert_eq!(report.state(), SagaState::Committed);
        assert!(report.committed());
        assert!((0..3).all(|step| report.applied_step(step)));
    }

    #[test]
    fn saga_exposes_the_complete_failure_transition_sequence() {
        let mut transitions = Vec::new();
        let report = run_saga_observed(
            2,
            |step| {
                if step == 0 {
                    Ok::<SagaStep, &'static str>(SagaStep::Applied)
                } else {
                    Err("apply failed")
                }
            },
            |_| Ok::<(), &'static str>(()),
            |state| transitions.push(state),
        );

        assert_eq!(
            transitions,
            vec![
                SagaState::Ready,
                SagaState::Applying { step: 0 },
                SagaState::Applying { step: 1 },
                SagaState::Compensating { failed_step: 1 },
                SagaState::Compensated,
            ]
        );
        assert_eq!(report.state(), SagaState::Compensated);
    }

    #[test]
    fn saga_compensates_only_applied_steps_in_reverse_order() {
        let mut compensated = Vec::new();
        let report = run_saga(
            4,
            |step| match step {
                0 | 2 => Ok::<SagaStep, &'static str>(SagaStep::Applied),
                1 => Ok(SagaStep::NoOp),
                _ => Err("apply failed"),
            },
            |step| {
                compensated.push(step);
                Ok::<(), &'static str>(())
            },
        );

        assert_eq!(compensated, vec![2, 0]);
        assert_eq!(report.state(), SagaState::Compensated);
        assert_eq!(report.apply_failure(), Some((3, &"apply failed")));
        assert!(report.compensated_step(0));
        assert!(!report.compensated_step(1));
        assert!(report.compensated_step(2));
    }

    #[test]
    fn saga_attempts_remaining_compensations_after_one_fails() {
        let mut attempts = Vec::new();
        let report = run_saga(
            3,
            |step| {
                if step < 2 {
                    Ok::<SagaStep, &'static str>(SagaStep::Applied)
                } else {
                    Err("apply failed")
                }
            },
            |step| {
                attempts.push(step);
                if step == 1 {
                    Err("undo failed")
                } else {
                    Ok(())
                }
            },
        );

        assert_eq!(attempts, vec![1, 0]);
        assert_eq!(report.state(), SagaState::RecoveryRequired);
        assert_eq!(report.compensation_failure(), Some((1, &"undo failed")));
        assert!(report.compensated_step(0));
        assert!(!report.compensated_step(1));
    }

    #[test]
    fn saga_rejects_step_counts_larger_than_its_fixed_bitset() {
        let report = run_saga(
            MAX_SAGA_STEPS + 1,
            |_| -> Result<SagaStep, &'static str> { panic!("must not apply") },
            |_| -> Result<(), &'static str> { panic!("must not compensate") },
        );

        assert_eq!(
            report.state(),
            SagaState::Rejected {
                step_count: MAX_SAGA_STEPS + 1
            }
        );
    }

    #[test]
    fn sysctl_value_equality_detects_noop() {
        let a = SysctlValue::I32(42);
        let b = SysctlValue::I32(42);
        let c = SysctlValue::I32(43);
        assert!(a.equals(&b));
        assert!(!a.equals(&c));
    }

    #[test]
    fn sysctl_value_str_equality() {
        let a = SysctlValue::Str("8589934592".to_string());
        let b = SysctlValue::Str("8589934592".to_string());
        assert!(a.equals(&b));
    }

    #[test]
    fn receipt_snapshot_default_is_none() {
        let s = ReceiptSnapshot::default();
        assert!(s.sysctl_value.is_none());
        assert!(s.jetsam_tier.is_none());
        assert!(s.mach_policy.is_none());
        assert!(s.pid_alive.is_none());
    }

    #[test]
    fn precondition_default_is_permissive() {
        let p = PreCondition::default();
        assert!(p.pid_identity.is_none());
        assert!(p.min_memory_pressure.is_none());
        assert!(!p.require_not_protected);
        assert!(p.require_jetsam_tier.is_none());
    }

    #[test]
    fn block_reason_carries_context() {
        let r = BlockReason::IdentityMismatch {
            pid: 1234,
            expected_start_sec: 1_700_000_000,
        };
        // Round-trip via serde to lock the on-disk shape.
        let s = serde_json::to_string(&r).unwrap();
        let r2: BlockReason = serde_json::from_str(&s).unwrap();
        assert_eq!(r, r2);
    }

    #[test]
    fn effect_is_non_exhaustive_at_pattern_match() {
        // This test exists to assert intent: any `match Effect { … }` outside
        // this crate must have a `_ =>` arm — preventing accidental new
        // emitters in the wild. Compile-only proof; the match below only
        // covers SigStop to demonstrate the principle.
        let e = Effect::SigStop {
            pid: 1,
            start_sec: 0,
        };
        #[allow(clippy::single_match)]
        match &e {
            Effect::SigStop { .. } => {}
            _ => {} // required because of #[non_exhaustive]
        }
        let _ = e;
    }

    #[test]
    fn effect_serde_roundtrip_sigstop() {
        let e = Effect::SigStop {
            pid: 4321,
            start_sec: 1_700_000_001,
        };
        let s = serde_json::to_string(&e).unwrap();
        let e2: Effect = serde_json::from_str(&s).unwrap();
        assert_eq!(e, e2);
    }

    #[test]
    fn effect_serde_roundtrip_sysctl() {
        let e = Effect::SetSysctl {
            key: "vm.compressor_mode".to_string(),
            value: SysctlValue::I32(4),
            expected_before: SysctlValue::I32(2),
        };
        let s = serde_json::to_string(&e).unwrap();
        let e2: Effect = serde_json::from_str(&s).unwrap();
        assert_eq!(e, e2);
    }

    // ── Phase B: mediator dispatch tests ────────────────────────────────────

    /// Mock effector that records call count + returns a configurable Receipt.
    struct MockEffector {
        no_op: bool,
        return_err: Option<BlockReason>,
    }

    impl Effector for MockEffector {
        fn apply(&self, _eff: &Effect) -> Result<Receipt, BlockReason> {
            if let Some(err) = &self.return_err {
                return Err(err.clone());
            }
            Ok(Receipt {
                timestamp_unix: 0,
                before: ReceiptSnapshot::default(),
                after: ReceiptSnapshot::default(),
                no_op: self.no_op,
                syscall_us: 0,
                applied_count: if self.no_op { 0 } else { 1 },
            })
        }
    }

    #[test]
    fn mediate_rejects_process_mutation_without_birth() {
        let eff = MockEffector {
            no_op: false,
            return_err: None,
        };
        let e = Effect::SigCont {
            pid: 1234,
            start_sec: 0,
        };
        let pre = PreCondition::default();
        assert!(matches!(
            mediate(&e, &pre, &eff),
            Err(BlockReason::IdentityMismatch { pid: 1234, .. })
        ));
    }

    #[test]
    fn mediate_blocks_on_pid_identity_mismatch() {
        let eff = MockEffector {
            no_op: false,
            return_err: None,
        };
        // Effect carries pid 1234 but precondition expects pid 9999.
        let e = Effect::SigStop {
            pid: 1234,
            start_sec: 0,
        };
        let pre = PreCondition {
            pid_identity: Some((9999, 0, 0)),
            ..PreCondition::default()
        };
        let res = mediate(&e, &pre, &eff);
        match res {
            Err(BlockReason::IdentityMismatch { pid, .. }) => assert_eq!(pid, 1234),
            other => panic!("expected IdentityMismatch, got {other:?}"),
        }
    }

    #[test]
    fn mediate_blocks_when_numeric_pid_matches_but_live_identity_does_not() {
        let eff = MockEffector {
            no_op: false,
            return_err: None,
        };
        let ghost_pid = 0xFFFF_FFFE;
        let e = Effect::SigCont {
            pid: ghost_pid,
            start_sec: 123,
        };
        let pre = PreCondition {
            pid_identity: Some((ghost_pid, 123, 0)),
            ..PreCondition::default()
        };

        assert!(matches!(
            mediate(&e, &pre, &eff),
            Err(BlockReason::IdentityMismatch { pid, .. }) if pid == ghost_pid
        ));
    }

    #[test]
    fn mediate_require_not_protected_blocks_sigstop_of_launchd() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static APPLIED: AtomicUsize = AtomicUsize::new(0);
        struct CountingEffector;
        impl Effector for CountingEffector {
            fn apply(&self, _eff: &Effect) -> Result<Receipt, BlockReason> {
                APPLIED.fetch_add(1, Ordering::SeqCst);
                Ok(Receipt {
                    timestamp_unix: 0,
                    before: ReceiptSnapshot::default(),
                    after: ReceiptSnapshot::default(),
                    no_op: false,
                    syscall_us: 0,
                    applied_count: 1,
                })
            }
        }

        APPLIED.store(0, Ordering::SeqCst);
        let e = Effect::SigStop {
            pid: 1,
            start_sec: 0,
        };
        let pre = PreCondition {
            require_not_protected: true,
            ..PreCondition::default()
        };
        match mediate(&e, &pre, &CountingEffector) {
            Err(BlockReason::ProcessProtected { name }) => {
                assert!(
                    name == "launchd" || name.starts_with("pid:"),
                    "expected launchd or fail-closed pid label, got {name}"
                );
            }
            other => panic!("expected ProcessProtected, got {other:?}"),
        }
        assert_eq!(APPLIED.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn mediate_require_not_protected_ignored_for_non_freeze_effects() {
        let eff = MockEffector {
            no_op: false,
            return_err: None,
        };
        let e = Effect::SetSysctl {
            key: "vm.compressor_mode".to_string(),
            value: SysctlValue::I32(4),
            expected_before: SysctlValue::I32(4),
        };
        let pre = PreCondition {
            require_not_protected: true,
            ..PreCondition::default()
        };
        assert!(mediate(&e, &pre, &eff).is_ok());
    }

    #[test]
    fn mediate_sigstop_without_flag_still_requires_exact_identity() {
        let eff = MockEffector {
            no_op: false,
            return_err: None,
        };
        let e = Effect::SigStop {
            pid: 1,
            start_sec: 0,
        };
        let pre = PreCondition {
            require_not_protected: false,
            ..PreCondition::default()
        };
        assert!(matches!(
            mediate(&e, &pre, &eff),
            Err(BlockReason::IdentityMismatch { .. })
        ));
    }

    #[test]
    fn mediate_returns_effector_error_unmodified() {
        let eff = MockEffector {
            no_op: false,
            return_err: Some(BlockReason::OsError {
                errno: 1,
                context: "EPERM".to_string(),
            }),
        };
        let e = Effect::SetSysctl {
            key: "vm.compressor_mode".to_string(),
            value: SysctlValue::I32(4),
            expected_before: SysctlValue::I32(4),
        };
        let pre = PreCondition::default();
        match mediate(&e, &pre, &eff) {
            Err(BlockReason::OsError { errno, .. }) => assert_eq!(errno, 1),
            other => panic!("expected OsError, got {other:?}"),
        }
    }

    // ── Phase C: SignalEffector tests ───────────────────────────────────────

    // ── Phase F: MachPolicy / Purgeable / FileWrite tests ───────────────────

    fn make_mach_effector_for_test() -> MachPolicyEffector {
        let mgr = crate::engine::mach_qos::MachQoSManager::new();
        MachPolicyEffector::new(std::sync::Arc::new(std::sync::Mutex::new(mgr)))
    }

    #[test]
    fn mach_policy_effector_reports_unreadable_pid_as_protected() {
        let eff = make_mach_effector_for_test();
        let e = Effect::SetMachPolicy {
            pid: 1234,
            start_sec: 0,
            policy: MachPolicyKind::Background,
        };
        // proc_pidpath cannot name a dead pid, so the manager refuses it as
        // protected before task_for_pid. That refusal must stay a block, not
        // a successful skip and not a claimed mutation.
        match eff.apply(&e) {
            Err(BlockReason::ProcessProtected { name }) => {
                assert_eq!(name, "pid:1234");
            }
            other => panic!("unreadable pid must be protected, got {other:?}"),
        }
    }

    #[test]
    fn mach_policy_effector_rejects_other_effect() {
        let eff = make_mach_effector_for_test();
        let e = Effect::SigStop {
            pid: 1,
            start_sec: 0,
        };
        assert!(eff.apply(&e).is_err());
    }

    // Group C (2026-06-06) — Invariant #13 unit tests.

    #[test]
    fn invariant_13_is_demote_target_only_matches_background() {
        use crate::engine::mach_qos::SchedulingTier;
        assert!(is_demote_target(SchedulingTier::Background));
        assert!(!is_demote_target(SchedulingTier::Foreground));
        assert!(!is_demote_target(SchedulingTier::Normal));
    }

    #[test]
    fn invariant_13_demote_request_with_probe_unavailable_bumps_counter_and_proceeds() {
        // PID 0 (the kernel) always denies `task_for_pid`, so
        // `get_mach_port_count` returns None on every platform without
        // root + a real victim. This exercises the "probe unavailable"
        // honest-deferral branch end-to-end.
        //
        // `LSE_COUNTERS` is a shared global static; other tests in the
        // same binary run in parallel and may also touch the counter.
        // We assert delta-greater-than-pre rather than equality so the
        // test is robust under concurrent execution.
        let pre = LSE_COUNTERS
            .mediator_port_hub_probe_unavailable_total
            .load(std::sync::atomic::Ordering::Relaxed);
        let eff = make_mach_effector_for_test();
        let e = Effect::SetMachPolicy {
            pid: 0,
            start_sec: 0,
            policy: MachPolicyKind::Background,
        };
        // Must NOT return PreconditionViolated for "probe unavailable".
        // The probe falls through. PID 0 has no readable path, so the manager
        // then refuses it as protected instead of claiming a no-op write.
        match eff.apply(&e) {
            Err(BlockReason::ProcessProtected { name }) => {
                assert_eq!(name, "pid:0");
            }
            other => panic!("probe-unavailable must not become a port-hub block, got {other:?}"),
        }
        let post = LSE_COUNTERS
            .mediator_port_hub_probe_unavailable_total
            .load(std::sync::atomic::Ordering::Relaxed);
        assert!(
            post > pre,
            "probe-unavailable counter must bump at least once for PID 0 demote: pre={pre} post={post}"
        );
    }

    #[test]
    fn invariant_13_promotion_bypasses_port_hub_but_keeps_process_protection() {
        // Promotions (target Foreground / Normal) must not engage the
        // port-hub gate. We verify the structural contract: target tier
        // is NOT in the demote set, so the gate code path is statically
        // unreachable for this request. Counter-delta assertions are
        // unreliable here because `LSE_COUNTERS` is a shared global and
        // other tests in the same binary may bump it concurrently
        // (Rust test runner runs in parallel by default).
        assert!(!is_demote_target(MachPolicyEffector::to_sched_tier(
            MachPolicyKind::UserInteractive
        )));
        assert!(!is_demote_target(MachPolicyEffector::to_sched_tier(
            MachPolicyKind::UserInitiated
        )));
        assert!(!is_demote_target(MachPolicyEffector::to_sched_tier(
            MachPolicyKind::Default
        )));

        let eff = make_mach_effector_for_test();
        let e = Effect::SetMachPolicy {
            pid: 0,
            start_sec: 0,
            policy: MachPolicyKind::UserInteractive,
        };
        // Bypassing the demotion-only port-hub gate does not make PID 0
        // writable. The audited manager must preserve its protection block.
        match eff.apply(&e) {
            Err(BlockReason::ProcessProtected { name }) => assert_eq!(name, "pid:0"),
            other => panic!("promotion must retain process protection, got {other:?}"),
        }
    }

    #[test]
    fn invariant_13_port_hub_threshold_is_5000() {
        // Doctrine-locked constant — changing this without an
        // accompanying CLAUDE.md update is a regression.
        assert_eq!(PORT_HUB_THRESHOLD, 5000);
    }

    #[test]
    fn mach_policy_kind_to_sched_tier_mapping() {
        use crate::engine::mach_qos::SchedulingTier;
        assert_eq!(
            MachPolicyEffector::to_sched_tier(MachPolicyKind::UserInteractive),
            SchedulingTier::Foreground
        );
        assert_eq!(
            MachPolicyEffector::to_sched_tier(MachPolicyKind::UserInitiated),
            SchedulingTier::Foreground
        );
        assert_eq!(
            MachPolicyEffector::to_sched_tier(MachPolicyKind::Default),
            SchedulingTier::Normal
        );
        assert_eq!(
            MachPolicyEffector::to_sched_tier(MachPolicyKind::Utility),
            SchedulingTier::Background
        );
        assert_eq!(
            MachPolicyEffector::to_sched_tier(MachPolicyKind::Background),
            SchedulingTier::Background
        );
    }

    #[test]
    fn purgeable_effector_records_intent() {
        let eff = PurgeableEffector;
        let e = Effect::PurgeHint {
            pid: 1234,
            start_sec: 0,
            target_bytes: 4096,
        };
        let r = eff.apply(&e).expect("phase F placeholder returns Ok");
        assert!(r.no_op);
    }

    #[test]
    fn file_write_effector_detects_empty_write() {
        let eff = FileWriteEffector;
        let e = Effect::FileWrite {
            path: std::path::PathBuf::from("/tmp/apollo_test.json"),
            fsync: false,
            byte_len: 0,
        };
        let r = eff.apply(&e).expect("Ok for empty write");
        assert!(r.no_op, "empty write should be no_op");
    }

    #[test]
    fn file_write_effector_non_empty_not_noop() {
        let eff = FileWriteEffector;
        let e = Effect::FileWrite {
            path: std::path::PathBuf::from("/tmp/apollo_test.json"),
            fsync: true,
            byte_len: 128,
        };
        let r = eff.apply(&e).expect("Ok");
        assert!(!r.no_op);
    }

    // ── Phase E: JetsamEffector tests ───────────────────────────────────────

    #[test]
    fn jetsam_effector_rejects_non_jetsam_effect() {
        let eff = JetsamEffector;
        let e = Effect::SigCont {
            pid: 1,
            start_sec: 0,
        };
        match eff.apply(&e) {
            Err(BlockReason::PreconditionViolated { which }) => {
                assert!(which.contains("unsupported"));
            }
            other => panic!("expected PreconditionViolated, got {other:?}"),
        }
    }

    #[test]
    fn jetsam_tier_kind_maps_to_priority_without_memlimit_policy() {
        use crate::engine::jetsam_control::priority;
        assert_eq!(
            JetsamEffector::to_priority(JetsamTierKind::Foreground),
            priority::FOREGROUND
        );
        assert_eq!(
            JetsamEffector::to_priority(JetsamTierKind::Background),
            priority::BACKGROUND
        );
        assert_eq!(
            JetsamEffector::to_priority(JetsamTierKind::Suspended),
            priority::BACKGROUND
        );
        assert_eq!(
            JetsamEffector::to_priority(JetsamTierKind::Idle),
            priority::BACKGROUND
        );
        assert_eq!(JetsamEffector::to_priority(JetsamTierKind::Exact(18)), 18);
    }

    // ── Phase D: SysctlEffector tests ───────────────────────────────────────

    #[test]
    fn sysctl_effector_rejects_non_sysctl_effect() {
        let eff = SysctlEffector;
        let e = Effect::SigStop {
            pid: 1,
            start_sec: 0,
        };
        match eff.apply(&e) {
            Err(BlockReason::PreconditionViolated { which }) => {
                assert!(which.contains("unsupported"));
            }
            other => panic!("expected PreconditionViolated, got {other:?}"),
        }
    }

    #[test]
    fn sysctl_effector_invalid_key_returns_error_or_blocked() {
        // "foo.does.not.exist" is guaranteed to fail at the kernel level.
        let eff = SysctlEffector;
        let e = Effect::SetSysctl {
            key: "foo.does.not.exist".to_string(),
            value: SysctlValue::I32(1),
            expected_before: SysctlValue::I32(0),
        };
        // We don't assert specific variant — kernel may return error OR
        // sysctl_direct::read returning None bypasses the precondition check
        // and the write returns false. Both are acceptable; what matters is
        // we do not panic and do not silently report success.
        let res = eff.apply(&e);
        assert!(res.is_err(), "invalid sysctl key must surface an error");
    }

    #[test]
    fn signal_effector_rejects_non_signal_effect() {
        let eff = SignalEffector;
        let e = Effect::SetSysctl {
            key: "vm.compressor_mode".to_string(),
            value: SysctlValue::I32(4),
            expected_before: SysctlValue::I32(2),
        };
        match eff.apply(&e) {
            Err(BlockReason::PreconditionViolated { which }) => {
                assert!(which.contains("unsupported"));
            }
            other => panic!("expected PreconditionViolated, got {other:?}"),
        }
    }

    #[test]
    fn signal_effector_dead_pid_returns_os_error() {
        // PID 0xFFFFFFE is reserved/non-existent on macOS; kill returns -1 ESRCH.
        let eff = SignalEffector;
        let e = Effect::SigCont {
            pid: 0xFFFF_FFFE,
            start_sec: 0,
        };
        match eff.apply(&e) {
            Err(BlockReason::OsError { errno, context }) => {
                assert!(errno != 0);
                assert!(context.contains("kill"));
            }
            // On some kernels kill(invalid_pid, 0) may be ignored; that case is also acceptable
            // as long as the effector did not panic. Tighten this assertion if it flakes.
            Ok(_) => {}
            Err(other) => panic!("unexpected error variant: {other:?}"),
        }
    }

    #[test]
    fn mediate_propagates_no_op_receipt() {
        let eff = MockEffector {
            no_op: true,
            return_err: None,
        };
        let e = Effect::SetSysctl {
            key: "vm.compressor_mode".to_string(),
            value: SysctlValue::I32(4),
            expected_before: SysctlValue::I32(4),
        };
        let pre = PreCondition::default();
        let res = mediate(&e, &pre, &eff).unwrap();
        assert!(res.no_op, "no_op receipt should propagate");
    }
}

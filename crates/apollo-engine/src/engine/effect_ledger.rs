//! Effect Ledger — reversibility by construction for every kernel mutation.
//!
//! Evolve iter-3 (2026-06-10). The 2026-06-10 fight-hunt confirmed NINE
//! instances of the same disease: Apollo applies a kernel side-effect
//! (nice, Mach tier, jetsam priority, App Nap, memlimit, Darwin-BG,
//! RT-band, E-core migration, io-throttle) and nothing ever reverts it.
//! Each was patched with an ad-hoc tracking structure (`boost_ledger`,
//! `interrupt_migrated_pids`, `last_applied_limits`, `app_napped`,
//! `last_markov_prethaw`) — five bespoke implementations of one idea.
//!
//! This module is the consolidation: ONE ledger where every applied
//! effect is recorded WITH its undo semantics, a justification tag, a
//! TTL, and the PID-identity guard. A periodic reconcile pass reverts
//! anything whose justification expired. New effectors inherit
//! reversibility by recording here — ratchets become impossible by
//! construction instead of being hunted one at a time.
//!
//! [Saltzer & Schroeder 1975] complete mediation — applied to the
//! RETURN path: every privileged mutation passes through one
//! revert-capable chokepoint.
//!
//! Semantics:
//! - `record(...)` upserts by (pid, kind); re-applying refreshes the TTL
//!   (a continuously-justified effect never expires).
//! - `reconcile(...)` drains entries past TTL, verifies PID identity
//!   (exact birth timestamp — recycled PIDs keep their fresh state), skips the
//!   current foreground pid, executes the undo, and removes the entry.
//! - `cleanup(live)` drops entries for exited PIDs (kernel already
//!   reclaimed everything — nothing to undo).
//! - Global-handle pattern (mirrors `effect_decay` / `boost_ledger`):
//!   producers sit deep in execute paths where threading a parameter
//!   through the signature chain is disruptive.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::engine::cognitive_contract::UnifiedIntent;
use crate::engine::decision_ledger::{
    DecisionId, DecisionLifecycle, ExecutionDisposition, ReceiptAttribution,
    ResolvedDecisionEpisode, ReversionReason,
};
use crate::engine::lock_ext::LockRecover;
use crate::engine::mach_qos::{MachQoSManager, SchedulingTier};
use crate::engine::process_identity::{BirthReadError, ProcessIdentity};

/// What was mutated and how to undo it. Each variant carries the prior
/// state when it is cheaply capturable; otherwise the undo restores the
/// kernel-default rest state (documented per variant).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum AppliedEffect {
    /// `setpriority(PRIO_PROCESS, pid, -N)` boost. Undo: restore the exact
    /// prior nice value so Apollo never overwrites another scheduler owner.
    Nice { pid: u32, prior: i32 },
    /// Mach task scheduling tier (set_tier). Undo: Normal — the kernel /
    /// runningboard re-elevates genuinely-foreground work from there.
    MachTier { pid: u32 },
    /// Explicit task latency/throughput QoS. Undo: both dimensions return
    /// to Default so the scheduler and runningboard regain full ownership.
    TaskQoS { pid: u32 },
    /// Jetsam band override (memorystatus priority). Undo: restore the
    /// captured prior band verbatim. `prior < 0` means the band was unreadable
    /// at apply time. The undo does not guess a band and does not report the
    /// restore as done; the receipt is NoOp.
    JetsamPriority { pid: u32, prior: i32 },
    /// App Nap suppression-token (set_app_nap true). Undo: release.
    AppNap { pid: u32 },
    /// Jetsam memlimit (set_memlimit). Undo: 0/0 = kernel-default
    /// unlimited.
    Memlimit { pid: u32 },
    /// PRIO_DARWIN_BG demotion (fallback E-core path). Undo: clear flag.
    DarwinBg { pid: u32 },
}

impl AppliedEffect {
    pub fn pid(&self) -> u32 {
        match *self {
            AppliedEffect::Nice { pid, .. }
            | AppliedEffect::MachTier { pid }
            | AppliedEffect::TaskQoS { pid }
            | AppliedEffect::JetsamPriority { pid, .. }
            | AppliedEffect::AppNap { pid }
            | AppliedEffect::Memlimit { pid }
            | AppliedEffect::DarwinBg { pid } => pid,
        }
    }

    /// Stable kind index — (pid, kind) is the upsert key. MUST stay in
    /// sync with the variant count.
    fn kind(&self) -> u8 {
        match self {
            AppliedEffect::Nice { .. } => 0,
            AppliedEffect::MachTier { .. } => 1,
            AppliedEffect::TaskQoS { .. } => 2,
            AppliedEffect::JetsamPriority { .. } => 3,
            AppliedEffect::AppNap { .. } => 4,
            AppliedEffect::Memlimit { .. } => 5,
            AppliedEffect::DarwinBg { .. } => 6,
        }
    }
}

fn target_pid(target: &str) -> Option<u32> {
    target
        .rsplit_once(":pid:")
        .and_then(|(_, pid)| pid.parse().ok())
        .or_else(|| target.strip_prefix("pid:").and_then(|pid| pid.parse().ok()))
}

fn effect_action_matches(effect: AppliedEffect, justification: &str, action_key: &str) -> bool {
    let family = action_key
        .split_once(':')
        .map_or(action_key, |(prefix, _)| prefix);
    match effect {
        AppliedEffect::Nice { .. } => {
            (family == "boost" && justification == "boost: renice -10")
                || (family == "thread_qos" && justification == "thread-qos fallback: nice -2")
        }
        AppliedEffect::MachTier { .. } => {
            (family == "boost" && justification == "boost: Foreground tier")
                || (action_key == "thermal_interrupt:mach_tier_background"
                    && justification == "thermal: E-core migration")
        }
        AppliedEffect::TaskQoS { .. } => {
            family == "boost" && justification == "boost: interactive task QoS"
        }
        // Two physically different syscalls and rollback obligations: a
        // memory-budget Memlimit receipt can NEVER parent an independent
        // Markov JetsamPriority effect just because the PID is the same.
        AppliedEffect::JetsamPriority { .. } => {
            action_key == "markov_prewarm:jetsam"
                && justification == "markov coalition pre-warm: jetsam FOREGROUND"
        }
        AppliedEffect::Memlimit { .. } => {
            action_key == "memorystatus:memory_budget"
                && justification == "memory-budget: jetsam inactive limit"
        }
        AppliedEffect::AppNap { .. } => family == "throttle",
        AppliedEffect::DarwinBg { .. } => {
            (family == "throttle")
                || (action_key == "thermal_interrupt:darwin_bg_enable"
                    && justification == "thermal: E-core migration")
        }
    }
}

#[derive(Debug, Clone)]
struct LedgerEntry {
    effect: AppliedEffect,
    applied_at: Instant,
    ttl: Duration,
    /// PID-identity guard: both components must match at undo time.
    start_sec: u64,
    start_usec: u64,
    /// Why the effect was applied — for the revert log line.
    justification: String,
    /// Number of consecutive undo failures for this applied effect. Retries
    /// remain enabled, but repeated attempts are not reported as new failures.
    revert_failures: u8,
    /// Decision that most recently established/refreshed this reversible
    /// effect. It lives with the effect so bounded DecisionLedger history cannot
    /// erase apply -> rollback lineage before the effect's TTL is reconciled.
    decision_id: Option<DecisionId>,
    /// A new physical application in the same PID+birth/family must not inherit
    /// an old Applied receipt, even if the current DecisionId has not arrived.
    /// This is a conservative same-boot replay fence, NOT an application-token
    /// witness; unknown application provenance remains non-authoritative.
    previous_owner_high_water: Option<DecisionId>,
    /// A later same-decision contradiction revokes the causal parent, not the
    /// physical obligation to undo this effect. Original receipts cannot
    /// restore this link by replay; only a newly recorded effect starts fresh.
    lineage_conflicted: bool,
    reversion_reason: ReversionReason,
}

/// Default TTL when a producer has no domain-specific lifetime. 10 min
/// matches the boost-decay calibration (61267d3): long enough that an
/// actively-justified effect is refreshed many times over, short enough
/// that stale state never survives a session phase change.
pub const DEFAULT_TTL: Duration = Duration::from_secs(600);
const REVERT_RETRY_TTL: Duration = Duration::from_secs(30);
const REVERT_SLOW_RETRY_TTL: Duration = Duration::from_secs(300);
const MAX_RECONCILE_RECEIPTS: usize = 640;
const MAX_EFFECT_LEDGER_ENTRIES: usize = crate::engine::contention_tracker::MAX_TRACKED_PIDS * 7;
const MAX_JUSTIFICATION_CHARS: usize = 160;

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(default)]
pub struct EffectLedgerPersisted {
    entries: Vec<PersistedLedgerEntry>,
    pub capacity_lost_total: u64,
    boot_id: Option<u64>,
    /// Original OS-wide CLOCK_MONOTONIC checkpoint, comparable after a
    /// same-boot daemon restart. Old checkpoints did not carry this witness:
    /// their effect obligations remain readable but are immediately DUE.
    #[serde(default)]
    captured_monotonic_ns: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct PersistedLedgerEntry {
    effect: AppliedEffect,
    remaining_ttl_millis: u64,
    start_sec: u64,
    #[serde(default)]
    start_usec: Option<u64>,
    justification: String,
    revert_failures: u8,
    #[serde(default)]
    decision_id: Option<DecisionId>,
    #[serde(default)]
    previous_owner_high_water: Option<DecisionId>,
    #[serde(default)]
    lineage_conflicted: bool,
    #[serde(default)]
    reversion_reason: ReversionReason,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EffectLedgerRestoreStats {
    pub restored: u64,
    pub rejected: u64,
    pub capacity_lost: u64,
}

fn jetsam_prior_can_be_restored(prior: i32) -> bool {
    prior >= 0
}

fn mach_tier_undo_disposition(
    disposition: crate::engine::mach_qos::QoSAuditDisposition,
    mutated: bool,
    cached_normal: bool,
) -> ReconcileDisposition {
    use crate::engine::mach_qos::QoSAuditDisposition;
    match disposition {
        QoSAuditDisposition::Applied if mutated => ReconcileDisposition::Reverted,
        // A userspace cached Normal tier is NOT an independent kernel
        // restoration ACK. Preserve the obligation if any future caller
        // regresses into the ordinary cached tier setter.
        QoSAuditDisposition::NoOp if cached_normal => ReconcileDisposition::Blocked,
        QoSAuditDisposition::Blocked => ReconcileDisposition::Blocked,
        QoSAuditDisposition::Applied | QoSAuditDisposition::NoOp | QoSAuditDisposition::Failed => {
            ReconcileDisposition::Failed
        }
    }
}

fn task_qos_undo_disposition(
    mutated: bool,
    success: bool,
    protected: bool,
) -> ReconcileDisposition {
    if mutated {
        ReconcileDisposition::Reverted
    } else if protected {
        ReconcileDisposition::Blocked
    } else if success {
        ReconcileDisposition::NoOp
    } else {
        ReconcileDisposition::Failed
    }
}

fn app_nap_undo_disposition(protected: bool, released: bool) -> ReconcileDisposition {
    if protected {
        ReconcileDisposition::Blocked
    } else if released {
        ReconcileDisposition::Reverted
    } else {
        ReconcileDisposition::Failed
    }
}

/// App Nap has the same native-ACK contract as MachTier and TaskQoS. An
/// accepted task_policy_set alone never retires a persisted suppression undo;
/// Unknown and contradictory post-states retain it for later reconciliation.
fn app_nap_verified_undo_disposition(
    protected: bool,
    released: bool,
    native_unsuppressed: Option<bool>,
) -> ReconcileDisposition {
    verified_mach_restore_disposition(
        app_nap_undo_disposition(protected, released),
        native_unsuppressed,
    )
}

fn errno_from_memorystatus(error: &str) -> Option<i32> {
    let rest = error.split("errno=").nth(1)?;
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        None
    } else {
        digits.parse().ok()
    }
}

pub fn memorystatus_errno(error: &str) -> Option<i32> {
    errno_from_memorystatus(error)
}

/// `accepted` wins. A stale errno must not turn a completed syscall into a block.
fn kernel_undo_disposition(accepted: bool, errno: Option<i32>) -> ReconcileDisposition {
    if accepted {
        ReconcileDisposition::Reverted
    } else if matches!(errno, Some(errno) if errno == libc::EPERM || errno == libc::EACCES) {
        ReconcileDisposition::Blocked
    } else {
        ReconcileDisposition::Failed
    }
}

pub fn memorystatus_permission_refusal(error: &str) -> bool {
    matches!(
        kernel_undo_disposition(false, errno_from_memorystatus(error)),
        ReconcileDisposition::Blocked
    )
}

fn retain_unresolved_undo(
    outcome: &mut ReconcileOutcome,
    entry: LedgerEntry,
    retry: &mut Vec<LedgerEntry>,
    disposition: ReconcileDisposition,
) {
    let pid = entry.effect.pid();
    outcome.push_receipt(ReconcileReceipt {
        effect: entry.effect,
        disposition,
        parent_decision_id: entry.decision_id,
        reason: entry.reversion_reason,
    });
    let mut entry = entry;
    if disposition == ReconcileDisposition::Failed {
        let first_failure = schedule_revert_retry(&mut entry);
        outcome.failed += u64::from(first_failure);
        tracing::warn!(
            pid,
            effect = ?entry.effect,
            justification = entry.justification,
            retry_attempt = entry.revert_failures,
            retry_after_secs = entry.ttl.as_secs(),
            "effect-ledger: revert failed; retry scheduled"
        );
    } else {
        let _ = schedule_revert_retry(&mut entry);
    }
    retry.push(entry);
}

fn schedule_revert_retry(entry: &mut LedgerEntry) -> bool {
    let first_failure = entry.revert_failures == 0;
    entry.revert_failures = entry.revert_failures.saturating_add(1);
    entry.applied_at = Instant::now();
    entry.ttl = if entry.revert_failures < 3 {
        REVERT_RETRY_TTL
    } else {
        REVERT_SLOW_RETRY_TTL
    };
    first_failure
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReconcileDisposition {
    Reverted,
    Failed,
    NoOp,
    /// The undo was refused by a protection. The effect stays for a later
    /// attempt. It is not a syscall failure and it is not a completed revert.
    Blocked,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReconcileReceipt {
    pub effect: AppliedEffect,
    pub disposition: ReconcileDisposition,
    pub parent_decision_id: Option<DecisionId>,
    pub reason: ReversionReason,
}

impl ReconcileReceipt {
    pub fn action_key(self) -> &'static str {
        match self.effect {
            AppliedEffect::Nice { .. } => "boost:effect_reconcile",
            AppliedEffect::MachTier { .. } | AppliedEffect::TaskQoS { .. } => {
                "interaction_qos:effect_reconcile"
            }
            AppliedEffect::JetsamPriority { .. } | AppliedEffect::Memlimit { .. } => {
                "memorystatus:effect_reconcile"
            }
            AppliedEffect::AppNap { .. } | AppliedEffect::DarwinBg { .. } => {
                "throttle:effect_reconcile"
            }
        }
    }

    pub fn target(self) -> String {
        format!("pid:{}", self.effect.pid())
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ReconcileOutcome {
    pub reverted: u64,
    pub failed: u64,
    pub receipts: Vec<ReconcileReceipt>,
    pub receipts_dropped: u64,
}

impl ReconcileOutcome {
    fn push_receipt(&mut self, receipt: ReconcileReceipt) {
        if self.receipts.len() < MAX_RECONCILE_RECEIPTS {
            self.receipts.push(receipt);
        } else {
            self.receipts_dropped = self.receipts_dropped.saturating_add(1);
        }
    }
}

pub struct EffectLedger {
    entries: HashMap<(u32, u8), LedgerEntry>,
}

/// These exact short-lived producer contracts expire even while their PID
/// remains foreground. After an unclean restart there is no live Markov or
/// acceleration lease to release; exempting them forever would strand a
/// reversible kernel mutation. Ordinary non-speculative effects retain the
/// previous foreground exemption. Never match arbitrary producer text.
fn requires_foreground_recovery(justification: &str) -> bool {
    matches!(
        justification,
        "markov coalition pre-warm: jetsam FOREGROUND"
            | "markov coalition pre-warm: Foreground tier"
            | "markov coalition pre-warm: interactive task QoS"
            | "acceleration lease: interactive task QoS"
            | "acceleration lease: nice fallback"
            | "native-prewrite:nice"
            | "native-prewrite:memlimit"
    )
}

impl EffectLedger {
    pub fn new() -> Self {
        Self {
            entries: HashMap::new(),
        }
    }

    /// Upsert an applied effect. Re-applying refreshes the TTL clock —
    /// a continuously-qualifying effect never expires.
    pub fn record(
        &mut self,
        effect: AppliedEffect,
        ttl: Duration,
        (start_sec, start_usec): (u64, u64),
        justification: &'static str,
    ) {
        if effect.pid() == 0 || start_sec == 0 || start_usec >= 1_000_000 {
            return;
        }
        let key = (effect.pid(), effect.kind());
        if self
            .entries
            .get(&key)
            .is_some_and(|prior| !prior.matches_birth((start_sec, start_usec)))
        {
            // Last-line defence for older/uncoordinated producers: a native
            // action that reached `record` is not proof that a stale PID's
            // original rollback can be destroyed. Conservatively keep the
            // existing obligation instead of silently transferring ownership.
            tracing::warn!(
                pid = effect.pid(),
                kind = effect.kind(),
                "effect-ledger: foreign-birth native effect refused; old undo retained"
            );
            return;
        }
        // A second Nice write changes the owner and TTL, not the original undo.
        let effect = if matches!(effect, AppliedEffect::Nice { .. }) {
            self.entries
                .get(&key)
                .filter(|e| e.matches_birth((start_sec, start_usec)))
                .map_or(effect, |e| e.effect)
        } else {
            effect
        };
        let previous_owner_high_water = self
            .entries
            .get(&key)
            .filter(|entry| entry.matches_birth((start_sec, start_usec)))
            .and_then(
                |entry| match (entry.previous_owner_high_water, entry.decision_id) {
                    (Some(floor), Some(bound)) => {
                        Some(if floor.0 >= bound.0 { floor } else { bound })
                    }
                    (Some(floor), None) => Some(floor),
                    (None, bound) => bound,
                },
            );
        self.entries.insert(
            key,
            LedgerEntry {
                effect,
                applied_at: Instant::now(),
                ttl,
                start_sec,
                start_usec,
                justification: justification.to_string(),
                revert_failures: 0,
                decision_id: None,
                previous_owner_high_water,
                lineage_conflicted: false,
                reversion_reason: ReversionReason::Unknown,
            },
        );
    }

    /// Bind the stable DecisionId only after the daemon has ingested the cycle's
    /// terminal actuator events. The effect entry already exists at this point;
    /// carrying the id here keeps rollback lineage alive for exactly as long as
    /// the reversible kernel effect itself remains live.
    pub fn bind_decision_lineage(
        &mut self,
        action_key: &str,
        target: &str,
        decision_id: DecisionId,
    ) -> usize {
        self.bind_decision_lineage_with_birth(action_key, target, decision_id, None)
    }

    /// Native ProcessBoost receipts have an exact process birth. A PID-only
    /// lineage match here could steal a newer effect after process recycling.
    fn bind_decision_lineage_with_birth(
        &mut self,
        action_key: &str,
        target: &str,
        decision_id: DecisionId,
        birth: Option<(u64, u64)>,
    ) -> usize {
        if decision_id.0 == 0 {
            return 0;
        }
        let Some(pid) = target_pid(target) else {
            return 0;
        };
        let mut bound = 0;
        for entry in self.entries.values_mut().filter(|entry| {
            entry.effect.pid() == pid
                && effect_action_matches(entry.effect, &entry.justification, action_key)
                && birth.is_none_or(|expected| entry.matches_birth(expected))
                && !entry.lineage_conflicted
                && entry
                    .previous_owner_high_water
                    .is_none_or(|prior| decision_id.0 > prior.0)
                // A later receipt with the same PID/family must not steal an
                // already owned effect. `record` clears this on real reapply.
                && entry.decision_id.is_none_or(|current| current == decision_id)
        }) {
            entry.decision_id = Some(decision_id);
            bound += 1;
        }
        bound
    }

    fn bind_resolved_decision_lineage(&mut self, episodes: &[ResolvedDecisionEpisode]) -> usize {
        let mut bound = 0;
        for episode in episodes {
            if !episode.coherent_terminal_receipt()
                || episode.envelope.lifecycle != DecisionLifecycle::Applied
                || !episode.envelope.receipt.as_ref().is_some_and(|receipt| {
                    receipt.receipt_id != 0
                        && receipt.disposition == ExecutionDisposition::Applied
                        && receipt
                            .attribution
                            .as_ref()
                            .is_some_and(ReceiptAttribution::grants_local_authority)
                })
            {
                // A previously bound effect is still physically outstanding
                // when the Ledger later observes a conflicting copy of its
                // Applied parent. Do not leave a false DecisionId on the
                // eventual rollback receipt, or let an old Applied replay
                // reinstate it. This never erases the effect or bypasses undo.
                for entry in self.entries.values_mut().filter(|entry| {
                    entry
                        .decision_id
                        .is_some_and(|old| old == episode.id || old == episode.envelope.id)
                }) {
                    if let Some(previous) = entry.decision_id {
                        entry.previous_owner_high_water =
                            Some(entry.previous_owner_high_water.map_or(previous, |prior| {
                                if prior.0 >= previous.0 {
                                    prior
                                } else {
                                    previous
                                }
                            }));
                    }
                    entry.decision_id = None;
                    entry.lineage_conflicted = true;
                }
                continue;
            }
            let birth = if episode.envelope.action_key.starts_with("boost:") {
                // Boost lineage must come from the original typed and locally
                // applied broker intent, not only a textual PID/target receipt.
                let Some(UnifiedIntent::ProcessBoost(intent)) =
                    episode.envelope.unified_intent.as_ref()
                else {
                    continue;
                };
                if intent.target.start_sec == 0
                    || intent.target.start_usec >= 1_000_000
                    || target_pid(&episode.envelope.target) != Some(intent.target.pid)
                    || !episode.envelope.receipt.as_ref().is_some_and(|receipt| {
                        matches!(receipt.attribution.as_ref(),
                            Some(ReceiptAttribution::Local { source }) if source == "actuation-broker")
                    })
                {
                    continue;
                }
                Some((intent.target.start_sec, intent.target.start_usec))
            } else if matches!(
                episode.envelope.action_key.as_str(),
                "memorystatus:memory_budget" | "markov_prewarm:jetsam"
            ) {
                let source_ok = episode.envelope.receipt.as_ref().is_some_and(|receipt| {
                    matches!(&receipt.attribution,
                        Some(ReceiptAttribution::Local { source })
                            if (episode.envelope.action_key == "memorystatus:memory_budget"
                                && source == "memory-budget"
                                && receipt.detail.strip_prefix("inactive_limit_mb=")
                                    .and_then(|n| n.parse::<u64>().ok())
                                    .is_some_and(|value| value > 0))
                            || (episode.envelope.action_key == "markov_prewarm:jetsam"
                                && source == "focus-markov"
                                && receipt.detail == "foreground jetsam band applied"))
                });
                let Some(pid) = target_pid(&episode.envelope.target).filter(|_| source_ok) else {
                    continue;
                };
                // A numerical PID, even with the right local source, is not
                // the XNU process instance that owns the original undo.
                // Require independently probed birth at the binding seam.
                let Ok(birth) = ProcessIdentity::probe_birth(pid) else {
                    continue;
                };
                Some(birth)
            } else if matches!(
                episode.envelope.action_key.as_str(),
                "thermal_interrupt:mach_tier_background" | "thermal_interrupt:darwin_bg_enable"
            ) {
                let expected_detail =
                    if episode.envelope.action_key == "thermal_interrupt:mach_tier_background" {
                        "Mach background tier applied"
                    } else {
                        "Darwin background priority applied"
                    };
                // The real resource-interrupt executor checks XNU birth just
                // before its authorized mutation, then records the corresponding
                // EffectLedger backstop. At the Ledger join a recycled numerical
                // PID or an unrelated Local Applied must not inherit that
                // backstop's DecisionId or certify its later restoration.
                let authentic_owner = episode.envelope.receipt.as_ref().is_some_and(|receipt| {
                    receipt.detail == expected_detail
                        && matches!(&receipt.attribution,
                            Some(ReceiptAttribution::Local { source })
                                if source == "resource-interrupt-main-loop")
                });
                let Some(pid) = target_pid(&episode.envelope.target).filter(|_| authentic_owner)
                else {
                    continue;
                };
                let Ok(birth) = ProcessIdentity::probe_birth(pid) else {
                    continue;
                };
                Some(birth)
            } else {
                None
            };
            bound += self.bind_decision_lineage_with_birth(
                &episode.envelope.action_key,
                &episode.envelope.target,
                episode.id,
                birth,
            );
        }
        bound
    }

    /// Remove an entry without undoing (the producer reverted it itself,
    /// or the justification is permanently settled).
    pub fn forget(&mut self, effect: &AppliedEffect) {
        self.entries.remove(&(effect.pid(), effect.kind()));
    }

    fn forget_if_justification(
        &mut self,
        effect: &AppliedEffect,
        justification: &'static str,
    ) -> bool {
        let key = (effect.pid(), effect.kind());
        if self
            .entries
            .get(&key)
            .is_some_and(|entry| entry.justification == justification)
        {
            self.entries.remove(&key);
            true
        } else {
            false
        }
    }

    /// Clear a confirmed dead lease's rollback only for its ORIGINAL PID
    /// incarnation. A newer lease can reuse the numeric PID, effect kind and
    /// producer label; an owner-string-only forget would delete its durable
    /// undo. This compare-and-remove is atomic under the global ledger lock.
    fn forget_if_justification_and_birth(
        &mut self,
        effect: &AppliedEffect,
        justification: &'static str,
        birth: (u64, u64),
    ) -> bool {
        if birth.0 == 0 || birth.1 >= 1_000_000 {
            return false;
        }
        let key = (effect.pid(), effect.kind());
        if self
            .entries
            .get(&key)
            .is_some_and(|entry| entry.justification == justification && entry.matches_birth(birth))
        {
            self.entries.remove(&key);
            true
        } else {
            false
        }
    }

    fn contains(&self, effect: &AppliedEffect) -> bool {
        self.entries.contains_key(&(effect.pid(), effect.kind()))
    }

    /// A durable rollback occupies the physical actuator slot even when a
    /// daemon restart has erased producer-specific in-memory PID markers.
    /// This intentionally does not probe the *current* PID birth: recycling
    /// cannot authorize a replacement that would overwrite the old undo.
    pub fn has_recorded_effect_slot(&self, effect: &AppliedEffect) -> bool {
        self.contains(effect)
    }

    /// A prewrite ownership fence for actions that touch several reversible
    /// kernel effect kinds. A stale numerical PID must not replace a
    /// checkpoint-restored undo belonging to an earlier process incarnation.
    /// No native PID probe is performed here: the caller supplies its already
    /// verified intended birth, while this table keeps the OLD owner's birth.
    pub fn actuator_slots_admit_birth(&self, effects: &[AppliedEffect], birth: (u64, u64)) -> bool {
        birth.0 != 0
            && birth.1 < 1_000_000
            && effects.iter().all(|effect| {
                effect.pid() != 0
                    && self
                        .entries
                        .get(&(effect.pid(), effect.kind()))
                        .is_none_or(|entry| entry.matches_birth(birth))
            })
    }

    fn contains_identity(&self, effect: &AppliedEffect, birth: (u64, u64)) -> bool {
        self.entries
            .get(&(effect.pid(), effect.kind()))
            .is_some_and(|entry| entry.matches_birth(birth))
    }

    fn is_owned_by(&self, effect: &AppliedEffect, justification: &'static str) -> bool {
        self.entries
            .get(&(effect.pid(), effect.kind()))
            .is_some_and(|entry| entry.justification == justification)
    }

    fn owner_birth_for_justification(
        &self,
        effect: &AppliedEffect,
        justification: &'static str,
    ) -> Option<(u64, u64)> {
        self.entries
            .get(&(effect.pid(), effect.kind()))
            .filter(|entry| entry.justification == justification)
            .map(|entry| (entry.start_sec, entry.start_usec))
    }

    fn refresh_if_justification(
        &mut self,
        effect: &AppliedEffect,
        ttl: Duration,
        birth: (u64, u64),
        justification: &'static str,
    ) -> bool {
        let Some(entry) = self.entries.get_mut(&(effect.pid(), effect.kind())) else {
            return false;
        };
        if entry.justification != justification || !entry.matches_birth(birth) {
            return false;
        }
        entry.applied_at = Instant::now();
        entry.ttl = ttl;
        true
    }

    /// Entries past TTL, excluding the foreground pid except for short-lived
    /// speculative Markov effects. A restarted daemon has no Markov lease to
    /// release them: retaining those effects for an arbitrarily long foreground
    /// session would violate their 5–20s ownership contract.
    /// Returned entries MUST be undone (or re-queued) by the caller.
    fn drain_expired(&mut self, foreground_pid: Option<u32>) -> Vec<LedgerEntry> {
        let now = Instant::now();
        let expired: Vec<(u32, u8)> = self
            .entries
            .iter()
            .filter(|((pid, _), e)| {
                (Some(*pid) != foreground_pid || requires_foreground_recovery(&e.justification))
                    && now.duration_since(e.applied_at) >= e.ttl
            })
            .map(|(k, _)| *k)
            .collect();
        expired
            .into_iter()
            .filter_map(|k| self.entries.remove(&k))
            .map(|mut entry| {
                if entry.revert_failures == 0 && entry.reversion_reason == ReversionReason::Unknown
                {
                    entry.reversion_reason = ReversionReason::TtlExpired;
                }
                entry
            })
            .collect()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn persisted(&self) -> EffectLedgerPersisted {
        self.persist_for_boot(current_boot_id())
    }

    fn persist_for_boot(&self, boot_id: Option<u64>) -> EffectLedgerPersisted {
        let now = Instant::now();
        // The persisted remaining TTL is measured at this Instant. Capture a
        // second OS-wide physical clock once for the entire checkpoint; it
        // cannot be reconstructed later from fresh daemon Instant objects.
        let captured_monotonic_ns = crate::engine::daemon_helpers::shared_host_monotonic_ns();
        let mut entries: Vec<_> = self
            .entries
            .values()
            .map(|entry| {
                let remaining = entry
                    .ttl
                    .saturating_sub(now.saturating_duration_since(entry.applied_at));
                PersistedLedgerEntry {
                    effect: entry.effect,
                    remaining_ttl_millis: remaining.as_millis().min(u128::from(u64::MAX)) as u64,
                    start_sec: entry.start_sec,
                    start_usec: Some(entry.start_usec),
                    justification: entry
                        .justification
                        .chars()
                        .take(MAX_JUSTIFICATION_CHARS)
                        .collect(),
                    revert_failures: entry.revert_failures,
                    decision_id: entry.decision_id,
                    previous_owner_high_water: entry.previous_owner_high_water,
                    lineage_conflicted: entry.lineage_conflicted,
                    reversion_reason: entry.reversion_reason,
                }
            })
            .collect();
        // If an impossible process-table explosion exceeds the bounded durable
        // envelope, keep effects whose rollback is due soonest and publish the
        // exact loss count. Never silently retain a random HashMap subset.
        entries.sort_by_key(|entry| {
            (
                entry.remaining_ttl_millis,
                entry.effect.pid(),
                entry.effect.kind(),
            )
        });
        let capacity_lost_total = entries.len().saturating_sub(MAX_EFFECT_LEDGER_ENTRIES) as u64;
        entries.truncate(MAX_EFFECT_LEDGER_ENTRIES);
        EffectLedgerPersisted {
            entries,
            capacity_lost_total,
            boot_id,
            captured_monotonic_ns,
        }
    }

    pub fn restore(persisted: EffectLedgerPersisted) -> (Self, EffectLedgerRestoreStats) {
        Self::restore_for_boot(persisted, current_boot_id())
    }

    fn restore_for_boot(
        persisted: EffectLedgerPersisted,
        current_boot: Option<u64>,
    ) -> (Self, EffectLedgerRestoreStats) {
        Self::restore_for_boot_at(
            persisted,
            current_boot,
            crate::engine::daemon_helpers::shared_host_monotonic_ns(),
        )
    }

    fn restore_for_boot_at(
        persisted: EffectLedgerPersisted,
        current_boot: Option<u64>,
        recovered_monotonic_ns: Option<u64>,
    ) -> (Self, EffectLedgerRestoreStats) {
        let mut ledger = Self::new();
        let mut stats = EffectLedgerRestoreStats {
            capacity_lost: persisted.capacity_lost_total,
            ..EffectLedgerRestoreStats::default()
        };
        if persisted.entries.len() > MAX_EFFECT_LEDGER_ENTRIES
            || current_boot.filter(|id| *id != 0).is_none()
            || persisted.boot_id != current_boot
        {
            stats.rejected = persisted.entries.len() as u64;
            return (ledger, stats);
        }
        // Missing, reversed or unavailable physical elapsed time cannot
        // renew an effect on restore. Keep its exact undo and birth identity,
        // but make it due for the existing recovery-only reconciliation.
        let elapsed_millis = persisted
            .captured_monotonic_ns
            .zip(recovered_monotonic_ns)
            .and_then(|(saved, now)| now.checked_sub(saved))
            .filter(|elapsed| *elapsed < u64::MAX / 1_000_000)
            .map(|elapsed| elapsed.saturating_add(999_999) / 1_000_000);
        let now = Instant::now();
        for entry in persisted.entries {
            let Some(start_usec) = entry.start_usec.filter(|usec| *usec < 1_000_000) else {
                stats.rejected = stats.rejected.saturating_add(1);
                continue;
            };
            if entry.effect.pid() == 0
                || entry.start_sec == 0
                || entry.justification.is_empty()
                || entry.justification.chars().count() > MAX_JUSTIFICATION_CHARS
            {
                stats.rejected = stats.rejected.saturating_add(1);
                continue;
            }
            let key = (entry.effect.pid(), entry.effect.kind());
            if ledger.entries.contains_key(&key) {
                stats.rejected = stats.rejected.saturating_add(1);
                continue;
            }
            ledger.entries.insert(
                key,
                LedgerEntry {
                    effect: entry.effect,
                    applied_at: now,
                    ttl: Duration::from_millis(elapsed_millis.map_or(0, |elapsed| {
                        entry.remaining_ttl_millis.saturating_sub(elapsed)
                    })),
                    start_sec: entry.start_sec,
                    start_usec,
                    justification: entry.justification,
                    revert_failures: entry.revert_failures,
                    decision_id: entry
                        .decision_id
                        .filter(|id| id.0 > 0 && !entry.lineage_conflicted),
                    previous_owner_high_water: entry
                        .previous_owner_high_water
                        .filter(|id| id.0 > 0),
                    lineage_conflicted: entry.lineage_conflicted,
                    reversion_reason: entry.reversion_reason,
                },
            );
            stats.restored = stats.restored.saturating_add(1);
        }
        (ledger, stats)
    }

    fn refresh_nice(&mut self, pid: u32, ttl: Duration, birth: (u64, u64)) -> bool {
        let Some(entry) = self.entries.get_mut(&(pid, 0)) else {
            return false;
        };
        if !entry.matches_birth(birth) {
            return false;
        }
        entry.applied_at = Instant::now();
        entry.ttl = ttl;
        true
    }
}

impl LedgerEntry {
    fn matches_birth(&self, birth: (u64, u64)) -> bool {
        birth.0 != 0 && birth == (self.start_sec, self.start_usec)
    }
}

fn current_boot_id() -> Option<u64> {
    crate::engine::daemon_helpers::system_boot_session().map(|(id, _)| id)
}

impl Default for EffectLedger {
    fn default() -> Self {
        Self::new()
    }
}

/// Physical prewrite intent, separate from the periodic learned-state
/// checkpoint. Neither its presence nor its durability is an Applied ACK.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct NativeUndoIntent {
    effect: AppliedEffect,
    start_sec: u64,
    start_usec: u64,
    owner: String,
    /// Set ONLY when retirement has completed independent kernel readback.
    /// Legacy WAL tombstones lack this evidence and must remain retained.
    #[serde(default)]
    retired_at_host_ns: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct NativeUndoWal {
    schema: u8,
    boot_id: u64,
    intents: Vec<NativeUndoIntent>,
    /// Completed readback/confirmed-exit, retained until old LearnedState
    /// checkpoints can no longer resurrect this previously settled effect.
    #[serde(default)]
    retired: Vec<NativeUndoIntent>,
}

const NATIVE_UNDO_WAL_SCHEMA: u8 = 1;
const MAX_NATIVE_UNDO_WAL_BYTES: u64 = 2 * 1024 * 1024;
const MAX_NATIVE_UNDO_WAL_INTENTS: usize = MAX_EFFECT_LEDGER_ENTRIES;
static NATIVE_UNDO_WAL_LOCK: Mutex<()> = Mutex::new(());

fn native_wal_payload_fits_durable_file(wal: &NativeUndoWal) -> std::io::Result<bool> {
    // policy_store::write_json_transactional emits PRETTY JSON. A compact
    // size check can succeed while the actual fsynced file exceeds the
    // loader's strict MAX_NATIVE_UNDO_WAL_BYTES limit at next startup.
    Ok(serde_json::to_vec_pretty(wal)
        .map_err(native_undo_io_error)?
        .len() as u64
        <= MAX_NATIVE_UNDO_WAL_BYTES)
}
// On a real daemon cold start, no native producer may pass admission until
// bootstrap has read and merged the durable prewrite WAL. Unit-only local
// fixtures keep the older in-memory scoped-guard contract independently.
static NATIVE_UNDO_RECOVERY_VALID: AtomicBool = AtomicBool::new(cfg!(test));

fn native_undo_io_error(message: impl std::fmt::Display) -> std::io::Error {
    std::io::Error::other(message.to_string())
}

fn native_undo_wal_path() -> std::path::PathBuf {
    std::path::Path::new(crate::engine::daemon_helpers::learned_state_path())
        .with_file_name("apollo_native_undo_wal.json")
}

fn load_native_undo_wal_at(path: &std::path::Path, boot: u64) -> std::io::Result<NativeUndoWal> {
    if boot == 0 {
        return Err(native_undo_io_error(
            "native undo WAL requires a nonzero XNU boot identity",
        ));
    }
    crate::engine::types::HardPath::verify_no_symlink(path).map_err(native_undo_io_error)?;
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(NativeUndoWal {
                schema: NATIVE_UNDO_WAL_SCHEMA,
                boot_id: boot,
                intents: Vec::new(),
                retired: Vec::new(),
            })
        }
        Err(error) => return Err(error),
    };
    if !metadata.is_file() || metadata.len() > MAX_NATIVE_UNDO_WAL_BYTES {
        return Err(native_undo_io_error(
            "native undo WAL not a bounded regular file",
        ));
    }
    let data = std::fs::read(path)?;
    let wal: NativeUndoWal = serde_json::from_slice(&data).map_err(native_undo_io_error)?;
    if wal.schema != NATIVE_UNDO_WAL_SCHEMA
        || wal.intents.len() > MAX_NATIVE_UNDO_WAL_INTENTS
        || wal.retired.len() > MAX_NATIVE_UNDO_WAL_INTENTS
    {
        return Err(native_undo_io_error(
            "native undo WAL schema or capacity invalid",
        ));
    }
    if wal.boot_id != boot {
        // A new OS boot destroys the earlier boot's process policies. Never
        // apply an old PID's preimage to a new kernel incarnation.
        return Ok(NativeUndoWal {
            schema: NATIVE_UNDO_WAL_SCHEMA,
            boot_id: boot,
            intents: Vec::new(),
            retired: Vec::new(),
        });
    }
    let mut occupied = HashSet::new();
    for intent in wal.intents.iter().chain(wal.retired.iter()) {
        if intent.effect.pid() == 0
            || intent.start_sec == 0
            || intent.start_usec >= 1_000_000
            || intent.owner.is_empty()
            || intent.owner.len() > MAX_JUSTIFICATION_CHARS
            || !matches!(
                intent.effect,
                AppliedEffect::Nice { .. } | AppliedEffect::Memlimit { .. }
            )
        {
            return Err(native_undo_io_error(
                "native undo WAL has invalid physical provenance",
            ));
        }
    }
    for intent in &wal.intents {
        if !occupied.insert((intent.effect.pid(), intent.effect.kind())) {
            return Err(native_undo_io_error(
                "native undo WAL has duplicate active physical ownership",
            ));
        }
    }
    // Retired receipts are historical, not active physical-slot owners.
    // Distinct verified lifecycle completions may use the same PID+kind.
    for (i, old) in wal.retired.iter().enumerate() {
        if wal.retired[..i].iter().any(|prior| {
            prior.effect == old.effect
                && (prior.start_sec, prior.start_usec) == (old.start_sec, old.start_usec)
        }) {
            return Err(native_undo_io_error(
                "native WAL has duplicate physical retirement",
            ));
        }
    }
    Ok(wal)
}

fn read_native_undo_wal_at(
    path: &std::path::Path,
    boot: u64,
) -> std::io::Result<Vec<NativeUndoIntent>> {
    let _lock = NATIVE_UNDO_WAL_LOCK
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    Ok(load_native_undo_wal_at(path, boot)?.intents)
}

fn arm_native_undo_wal_at(
    path: &std::path::Path,
    boot: u64,
    effect: AppliedEffect,
    birth: (u64, u64),
    owner: &str,
) -> std::io::Result<AppliedEffect> {
    if effect.pid() == 0
        || birth.0 == 0
        || birth.1 >= 1_000_000
        || owner.is_empty()
        || owner.len() > MAX_JUSTIFICATION_CHARS
        || !matches!(
            effect,
            AppliedEffect::Nice { .. } | AppliedEffect::Memlimit { .. }
        )
    {
        return Err(native_undo_io_error(
            "invalid native prewrite owner, pid or birth",
        ));
    }
    let _lock = NATIVE_UNDO_WAL_LOCK
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let mut wal = load_native_undo_wal_at(path, boot)?;
    let existing = wal
        .intents
        .iter()
        .find(|entry| (entry.effect.pid(), entry.effect.kind()) == (effect.pid(), effect.kind()));
    let preserved = if let Some(previous) = existing {
        if (previous.start_sec, previous.start_usec) != birth {
            return Err(native_undo_io_error(
                "a different PID birth still owns the physical prewrite rollback",
            ));
        }
        // Never replace the ORIGINAL Nice baseline on a same-birth update.
        previous.effect
    } else {
        if wal.intents.len() >= MAX_NATIVE_UNDO_WAL_INTENTS {
            return Err(native_undo_io_error(
                "native undo WAL full: refusing physical mutation",
            ));
        }
        wal.intents.push(NativeUndoIntent {
            effect,
            start_sec: birth.0,
            start_usec: birth.1,
            owner: owner.into(),
            retired_at_host_ns: None,
        });
        effect
    };
    if !native_wal_payload_fits_durable_file(&wal)? {
        return Err(native_undo_io_error(
            "bounded native WAL byte budget exceeded",
        ));
    }
    // This writer fsyncs the replacement, atomically renames and fsyncs the
    // parent. A pending intent is authoritative ONLY as an undo obligation.
    crate::engine::policy_store::write_json_transactional(path, &wal, Some(0o600))?;
    Ok(preserved)
}

fn retire_native_undo_wal_at(
    path: &std::path::Path,
    boot: u64,
    effect: AppliedEffect,
    birth: (u64, u64),
) -> std::io::Result<()> {
    let _lock = NATIVE_UNDO_WAL_LOCK
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let mut wal = load_native_undo_wal_at(path, boot)?;
    let original = wal
        .intents
        .iter()
        .find(|intent| intent.effect == effect && (intent.start_sec, intent.start_usec) == birth)
        .cloned();
    let Some(mut retired) = original else {
        // No WAL intent exists for legacy entries, but an attempt to retire a
        // different birth or preimage must NOT mutate someone else's slot.
        if wal.intents.iter().any(|intent| {
            (intent.effect.pid(), intent.effect.kind()) == (effect.pid(), effect.kind())
        }) {
            return Err(native_undo_io_error(
                "native undo retirement conflicts with another physical owner",
            ));
        }
        return Ok(());
    };
    let already_settled = wal.retired.iter().any(|prior| {
        prior.effect == retired.effect
            && (prior.start_sec, prior.start_usec) == (retired.start_sec, retired.start_usec)
    });
    if !already_settled && wal.retired.len() >= MAX_NATIVE_UNDO_WAL_INTENTS {
        return Err(native_undo_io_error(
            "retirement tombstone capacity exhausted: retaining active undo",
        ));
    }
    if !already_settled {
        // This witness is captured only AFTER an independent native restore
        // succeeded or process exit/recycle was proved, and BEFORE the durable
        // tombstone write. An unavailable monotonic clock forbids GC forever,
        // not physical undo: the active entry is still retired transactionally.
        retired.retired_at_host_ns =
            crate::engine::daemon_helpers::shared_host_monotonic_ns().filter(|ns| *ns > 0);
        wal.retired.push(retired);
    }
    wal.intents
        .retain(|intent| intent.effect != effect || (intent.start_sec, intent.start_usec) != birth);
    if !native_wal_payload_fits_durable_file(&wal)? {
        return Err(native_undo_io_error(
            "retirement exceeds durable WAL byte capacity: retaining active undo",
        ));
    }
    crate::engine::policy_store::write_json_transactional(path, &wal, Some(0o600))
}

fn merge_replayed_native_undo_intents(
    ledger: &mut EffectLedger,
    intents: &[NativeUndoIntent],
) -> std::io::Result<usize> {
    if intents.len() > MAX_NATIVE_UNDO_WAL_INTENTS {
        return Err(native_undo_io_error(
            "native WAL replay exceeds bounded recovery capacity",
        ));
    }
    // Validate the complete batch BEFORE inserting any receipt. Partial
    // import could allow a later physical write to take authority from a
    // corrupted or foreign-birth durable obligation.
    for intent in intents {
        let owner = (intent.start_sec, intent.start_usec);
        if intent.effect.pid() == 0
            || owner.0 == 0
            || owner.1 >= 1_000_000
            || !matches!(
                intent.effect,
                AppliedEffect::Nice { .. } | AppliedEffect::Memlimit { .. }
            )
            || ledger
                .entries
                .get(&(intent.effect.pid(), intent.effect.kind()))
                .is_some_and(|entry| !entry.matches_birth(owner) || entry.effect != intent.effect)
        {
            return Err(native_undo_io_error(
                "native WAL replay conflicts with existing physical rollback provenance",
            ));
        }
    }
    for intent in intents {
        let owner = (intent.start_sec, intent.start_usec);
        if ledger
            .entries
            .contains_key(&(intent.effect.pid(), intent.effect.kind()))
        {
            // The periodic checkpoint already captured this exact physical
            // undo. Re-recording the WAL resets DecisionId, a revoked
            // lineage, retry count and TTL; the WAL is only an independent
            // crash-recovery witness and must not create a new application.
            // Identity+original preimage were checked for every entry above.
            continue;
        }
        let reason = match intent.effect {
            AppliedEffect::Nice { .. } => "native-prewrite:nice",
            AppliedEffect::Memlimit { .. } => "native-prewrite:memlimit",
            _ => unreachable!("validated above"),
        };
        // Zero TTL and no DecisionId: crash may have happened before the
        // syscall, during it or after it. Only independent XNU readback can
        // finish the physical obligation; the WAL never grants Applied.
        ledger.record(intent.effect, Duration::ZERO, owner, reason);
    }
    Ok(intents.len())
}

fn reconcile_retired_prewrite_against_checkpoint(
    ledger: &mut EffectLedger,
    wal: &NativeUndoWal,
) -> std::io::Result<usize> {
    let mut removed = 0;
    for retired in &wal.retired {
        let key = (retired.effect.pid(), retired.effect.kind());
        // Even if a NEW arm has the same PID, birth, kind and preimage, it
        // cannot inherit a retired treatment's DecisionId. There is no
        // per-action kernel token proving which same-looking application a
        // periodic checkpoint captured. Discard this ambiguous attribution
        // and reconstruct the active WAL intent as unknown/due below.
        if ledger.entries.get(&key).is_some_and(|entry| {
            entry.matches_birth((retired.start_sec, retired.start_usec))
                && entry.effect == retired.effect
        }) {
            ledger.entries.remove(&key);
            removed += 1;
        }
    }
    Ok(removed)
}

/// Only a durable LearnedState checkpoint whose original physical capture
/// postdates an exact retirement may certify that the old tombstone is no
/// longer required to guard replay. Never infer completion by age or order.
#[cfg(test)]
fn compact_retired_native_undo_after_checkpoint(
    wal: &mut NativeUndoWal,
    checkpoint: &EffectLedgerPersisted,
    boot: u64,
) -> usize {
    let before = wal.retired.len();
    let keep = |retired: &NativeUndoIntent| {
        !checkpoint_proves_retired_native_undo_can_be_dropped(wal, retired, checkpoint, boot)
    };
    let retained: Vec<_> = wal
        .retired
        .iter()
        .filter(|retired| keep(retired))
        .cloned()
        .collect();
    wal.retired = retained;
    before - wal.retired.len()
}

fn checkpoint_proves_retired_native_undo_can_be_dropped(
    wal: &NativeUndoWal,
    retired: &NativeUndoIntent,
    checkpoint: &EffectLedgerPersisted,
    boot: u64,
) -> bool {
    if boot == 0
        || wal.boot_id != boot
        || checkpoint.boot_id != Some(boot)
        || checkpoint.capacity_lost_total != 0
        || checkpoint.entries.len() > MAX_EFFECT_LEDGER_ENTRIES
    {
        return false;
    }
    let Some(captured_host_ns) = checkpoint.captured_monotonic_ns.filter(|ns| *ns > 0) else {
        return false;
    };
    // A tombstone cannot be discarded if a newer active prewrite for the
    // identical physical incarnation remains unknown, or if the durable
    // checkpoint still contains that original rollback obligation.
    let still_active = wal.intents.iter().any(|intent| {
        intent.effect == retired.effect
            && (intent.start_sec, intent.start_usec) == (retired.start_sec, retired.start_usec)
    });
    let checkpoint_still_owns = checkpoint.entries.iter().any(|entry| {
        entry.effect.pid() == retired.effect.pid()
            && entry.effect.kind() == retired.effect.kind()
            && entry.start_sec == retired.start_sec
            && entry.start_usec == Some(retired.start_usec)
    });
    let proven_later = retired
        .retired_at_host_ns
        .is_some_and(|retired_at| retired_at > 0 && captured_host_ns > retired_at);
    !still_active && !checkpoint_still_owns && proven_later
}

/// Parse exactly the requested committed generation, not
/// LearnedState::load()'s fallback to `*.previous`. Both the primary and
/// transactional backup must independently prove safe GC, because startup
/// legitimately falls back to the older file if the newest one is corrupt.
fn read_native_undo_checkpoint_exact(
    path: &std::path::Path,
) -> std::io::Result<EffectLedgerPersisted> {
    use std::io::Read;
    #[derive(Deserialize)]
    struct NativeUndoCheckpointProof {
        version: u32,
        effect_ledger: Option<EffectLedgerPersisted>,
    }
    const MAX_CHECKPOINT_BYTES: u64 = 64 * 1024 * 1024;
    crate::engine::types::HardPath::verify_no_symlink(path).map_err(native_undo_io_error)?;
    let metadata = std::fs::symlink_metadata(path)?;
    if !metadata.is_file() || metadata.len() > MAX_CHECKPOINT_BYTES {
        return Err(native_undo_io_error(
            "learned-state checkpoint not a bounded regular file",
        ));
    }
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    std::fs::File::open(path)?
        .take(MAX_CHECKPOINT_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_CHECKPOINT_BYTES {
        return Err(native_undo_io_error(
            "learned-state grew beyond bounded checkpoint",
        ));
    }
    let parsed: NativeUndoCheckpointProof =
        serde_json::from_slice(&bytes).map_err(native_undo_io_error)?;
    if parsed.version != crate::engine::learned_state::CURRENT_SCHEMA_VERSION {
        return Err(native_undo_io_error(
            "unverified learned-state version: keeping durable WAL tombstones",
        ));
    }
    parsed
        .effect_ledger
        .ok_or_else(|| native_undo_io_error("checkpoint omits EffectLedger recovery proof"))
}

/// Compaction is intentionally subordinate to a REAL committed LearnedState
/// file, never a caller's in-memory checkpoint or a high-water counter. If
/// either source is invalid, fail closed and retain all durable tombstones.
/// Runs at the existing periodic-persistence cadence, not every daemon cycle.
pub fn compact_native_undo_after_durable_learned_checkpoint(
    learned_path: &std::path::Path,
) -> std::io::Result<usize> {
    if !NATIVE_UNDO_RECOVERY_VALID.load(Ordering::Acquire) {
        return Err(native_undo_io_error(
            "native WAL invalid; cannot compact physical retirements",
        ));
    }
    let boot = current_boot_id()
        .filter(|id| *id > 0)
        .ok_or_else(|| native_undo_io_error("missing OS boot identity during WAL compaction"))?;
    compact_native_undo_wal_at(&native_undo_wal_path(), learned_path, boot)
}

fn compact_native_undo_wal_at(
    wal_path: &std::path::Path,
    learned_path: &std::path::Path,
    boot: u64,
) -> std::io::Result<usize> {
    let _lock = NATIVE_UNDO_WAL_LOCK
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let mut wal = load_native_undo_wal_at(wal_path, boot)?;
    if wal.retired.is_empty() {
        return Ok(0);
    }
    // Hold the same checkpoint lock used by EVERY LearnedState writer across
    // reading BOTH recoverable generations AND the WAL's fsynced tombstone
    // reduction. WAL->checkpoint is the only permitted lock order.
    crate::engine::policy_store::with_transactional_checkpoint_lock(|checkpoint_guard| {
        let primary = read_native_undo_checkpoint_exact(learned_path)?;
        let file_name = learned_path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| native_undo_io_error("checkpoint name invalid"))?;
        let backup_path = learned_path.with_file_name(format!("{file_name}.previous"));
        let backup = match std::fs::symlink_metadata(&backup_path) {
            Ok(_) => Some(read_native_undo_checkpoint_exact(&backup_path)?),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        let before = wal.retired.len();
        let retained: Vec<_> = wal
            .retired
            .iter()
            .filter(|retired| {
                !checkpoint_proves_retired_native_undo_can_be_dropped(&wal, retired, &primary, boot)
                    || backup.as_ref().is_some_and(|older| {
                        !checkpoint_proves_retired_native_undo_can_be_dropped(
                            &wal, retired, older, boot,
                        )
                    })
            })
            .cloned()
            .collect();
        wal.retired = retained;
        let count = before - wal.retired.len();
        if count == 0 {
            return Ok(0);
        }
        if !native_wal_payload_fits_durable_file(&wal)? {
            return Err(native_undo_io_error(
                "compact native WAL exceeds bounded storage",
            ));
        }
        checkpoint_guard.write_json_transactional(wal_path, &wal, Some(0o600))?;
        Ok(count)
    })
}

/// Called AFTER restoring the periodic LearnedState, before any new native
/// actuation. Failure fences every cooperative physical writer, not merely
/// the kind whose persisted data could not be authenticated.
pub fn recover_native_undo_wal_global() -> std::io::Result<usize> {
    let result = current_boot_id()
        .filter(|boot| *boot != 0)
        .ok_or_else(|| native_undo_io_error("unavailable native boot identity"))
        .and_then(|boot| {
            let _lock = NATIVE_UNDO_WAL_LOCK
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            load_native_undo_wal_at(&native_undo_wal_path(), boot)
        })
        .and_then(|wal| {
            with_quiescent_native_slots(|| {
                with_global(|ledger| {
                    // A rejected merge must not leave a partially edited
                    // recovery ledger. Only publish a complete authenticated
                    // ledger after tombstones and outstanding arms reconcile.
                    let mut staged = EffectLedger {
                        entries: ledger.entries.clone(),
                    };
                    reconcile_retired_prewrite_against_checkpoint(&mut staged, &wal)?;
                    let restored = merge_replayed_native_undo_intents(&mut staged, &wal.intents)?;
                    ledger.entries = staged.entries;
                    Ok(restored)
                })
            })
        });
    NATIVE_UNDO_RECOVERY_VALID.store(result.is_ok(), Ordering::Release);
    result
}

fn enroll_native_prewrite_in_ledger(
    ledger: &mut EffectLedger,
    original: AppliedEffect,
    birth: (u64, u64),
) -> bool {
    if !ledger.actuator_slots_admit_birth(&[original], birth) {
        return false;
    }
    if let Some(existing) = ledger.entries.get(&(original.pid(), original.kind())) {
        // Existing same-birth physical obligation was already registered by
        // a completed action or restored checkpoint. Arming an additional
        // fsynced intent is NOT a new Applied receipt and cannot reset its
        // revocation, lineage high-water, TTL, or original preimage.
        return existing.matches_birth(birth) && existing.effect == original;
    }
    let reason = match original {
        AppliedEffect::Nice { .. } => "native-prewrite:nice",
        AppliedEffect::Memlimit { .. } => "native-prewrite:memlimit",
        _ => return false,
    };
    ledger.record(original, Duration::ZERO, birth, reason);
    ledger.contains_identity(&original, birth) && ledger.has_recorded_effect_slot(&original)
}

/// Physical prewrite, explicitly BEFORE the XNU syscall. File+parent fsync
/// must succeed and the same birth must acquire an in-memory undo obligation.
/// This is an intent, NOT a confirmed kernel application/DecisionId.
pub fn arm_native_undo_prewrite_global(
    effect: AppliedEffect,
    birth: (u64, u64),
    justification: &'static str,
) -> std::io::Result<()> {
    if !NATIVE_UNDO_RECOVERY_VALID.load(Ordering::Acquire) {
        return Err(native_undo_io_error(
            "native undo recovery invalid: no physical writes",
        ));
    }
    let boot = current_boot_id()
        .filter(|boot| *boot != 0)
        .ok_or_else(|| native_undo_io_error("native boot identity unavailable"))?;
    let original_effect = with_global(|ledger| {
        if !ledger.actuator_slots_admit_birth(&[effect], birth) {
            return None;
        }
        Some(
            ledger
                .entries
                .get(&(effect.pid(), effect.kind()))
                .map_or(effect, |entry| entry.effect),
        )
    })
    .ok_or_else(|| native_undo_io_error("another PID birth owns physical undo before WAL"))?;
    let original = arm_native_undo_wal_at(
        &native_undo_wal_path(),
        boot,
        original_effect,
        birth,
        justification,
    )?;
    let recorded = with_global(|ledger| enroll_native_prewrite_in_ledger(ledger, original, birth));
    if !recorded {
        return Err(native_undo_io_error(
            "in-memory undo registration failed after durable WAL arm",
        ));
    }
    Ok(())
}

/// An existing legacy same-birth ledger owner is not proof it was ever
/// prewritten to durable storage. Nondefault Memlimit renewals require BOTH.
pub fn has_native_undo_prewrite_global(
    effect: AppliedEffect,
    birth: (u64, u64),
) -> std::io::Result<bool> {
    let boot = current_boot_id()
        .filter(|id| *id != 0)
        .ok_or_else(|| native_undo_io_error("native boot identity unavailable"))?;
    let intents = read_native_undo_wal_at(&native_undo_wal_path(), boot)?;
    Ok(intents.iter().any(|intent| {
        intent.effect.pid() == effect.pid()
            && intent.effect.kind() == effect.kind()
            && (intent.start_sec, intent.start_usec) == birth
    }))
}

fn retire_native_undo_after_confirmed_restore(
    effect: AppliedEffect,
    birth: (u64, u64),
) -> std::io::Result<()> {
    let boot = current_boot_id().filter(|boot| *boot != 0).ok_or_else(|| {
        native_undo_io_error("native boot identity unavailable for WAL retirement")
    })?;
    retire_native_undo_wal_at(&native_undo_wal_path(), boot, effect, birth)
}

// ── Global handle ────────────────────────────────────────────────────────────

static GLOBAL: Mutex<Option<EffectLedger>> = Mutex::new(None);

fn with_global<R>(f: impl FnOnce(&mut EffectLedger) -> R) -> R {
    let mut guard = GLOBAL.lock().unwrap_or_else(|e| e.into_inner());
    f(guard.get_or_insert_with(EffectLedger::new))
}

/// Producer API: record an applied effect against the global ledger.
pub fn record_global(
    effect: AppliedEffect,
    ttl: Duration,
    birth: (u64, u64),
    justification: &'static str,
) {
    with_global(|l| l.record(effect, ttl, birth, justification));
}

/// Commit a new causal owner only after an independent kernel readback
/// verified the requested state, and only if its undo was recorded exactly.
/// An uncertain syscall already has a durable prewrite obligation; it is NOT
/// a new Applied parent and cannot reset previous revocation on record().
pub fn commit_verified_native_effect(
    write_accepted: bool,
    native_ack: Option<bool>,
    commit: impl FnOnce() -> bool,
) -> bool {
    if !write_accepted || native_ack != Some(true) {
        return false;
    }
    commit()
}

pub fn bind_decision_lineage_global(
    action_key: &str,
    target: &str,
    decision_id: DecisionId,
) -> usize {
    with_global(|ledger| ledger.bind_decision_lineage(action_key, target, decision_id))
}

pub fn bind_resolved_decision_lineage_global(episodes: &[ResolvedDecisionEpisode]) -> usize {
    with_global(|ledger| ledger.bind_resolved_decision_lineage(episodes))
}

/// Refresh a nice effect already owned by Apollo without replacing its saved
/// prior value. Returns false when no owned nice effect exists.
pub fn refresh_nice_global(pid: u32, ttl: Duration, birth: (u64, u64)) -> bool {
    with_global(|ledger| ledger.refresh_nice(pid, ttl, birth))
}

/// Producer API: forget without undo (producer reverted it itself).
pub fn forget_global(effect: &AppliedEffect) {
    with_global(|l| l.forget(effect));
}

/// Forget only when the current ledger owner matches the caller. This avoids
/// an older lease deleting a newer producer's reversal backstop.
pub fn forget_global_if_justification(effect: &AppliedEffect, justification: &'static str) -> bool {
    with_global(|ledger| ledger.forget_if_justification(effect, justification))
}

/// Markov recycle path: compare both producer ownership and original
/// PID+nacimiento in one lock. Unknown birth cannot erase any undo.
pub fn forget_global_if_justification_and_birth(
    effect: &AppliedEffect,
    justification: &'static str,
    birth: (u64, u64),
) -> bool {
    with_global(|ledger| ledger.forget_if_justification_and_birth(effect, justification, birth))
}

pub fn is_global_owner_for_birth(
    effect: &AppliedEffect,
    justification: &'static str,
    birth: (u64, u64),
) -> bool {
    with_global(|ledger| {
        ledger.is_owned_by(effect, justification) && ledger.contains_identity(effect, birth)
    })
}

/// Durable owner birth without probing the current numerical PID. A stale
/// restore may run after PID reuse or while XNU denies a new identity probe:
/// probing the *new* process cannot identify the birth stored for rollback.
/// This is ledger provenance only, never native ACK or actuation authority.
pub fn global_owner_birth_for_justification(
    effect: &AppliedEffect,
    justification: &'static str,
) -> Option<(u64, u64)> {
    with_global(|ledger| ledger.owner_birth_for_justification(effect, justification))
}

pub fn is_global_owner(effect: &AppliedEffect, justification: &'static str) -> bool {
    let birth = crate::engine::daemon_helpers::pid_start_time(effect.pid());
    with_global(|ledger| {
        ledger.contains_identity(effect, birth) && ledger.is_owned_by(effect, justification)
    })
}

/// Returns true when any Apollo producer currently owns this effect kind for
/// the PID. Lease-style producers use this before mutation so they do not
/// replace another producer's rollback backstop.
pub fn is_global_tracked(effect: &AppliedEffect) -> bool {
    let birth = crate::engine::daemon_helpers::pid_start_time(effect.pid());
    with_global(|ledger| ledger.contains_identity(effect, birth))
}

/// Durable actuator-slot reservation, independent of present PID birth. A
/// caller about to mutate cannot turn an old A obligation into B's new entry
/// by overwriting the shared `(pid, effect_kind)` ledger key on replay.
pub fn has_global_recorded_effect_slot(effect: &AppliedEffect) -> bool {
    with_global(|ledger| ledger.has_recorded_effect_slot(effect))
}

/// Check all kinds together under one ledger lock before a producer performs
/// a PID-only native write. A rejected candidate NEVER forgets the old undo.
pub fn global_actuator_slots_admit_birth(effects: &[AppliedEffect], birth: (u64, u64)) -> bool {
    with_global(|ledger| ledger.actuator_slots_admit_birth(effects, birth))
}

/// A separate in-flight coordination table: the EffectLedger mutex is not
/// held while XNU is invoked, and no native callback can deadlock by trying
/// to record its own rollback. Reservations are scoped to the *physical*
/// actuator (numeric PID + effect kind), never action_key or proposal order.
#[derive(Default)]
struct NativeSlotState {
    in_flight: HashSet<(u32, u8)>,
    reconciling: bool,
}

static IN_FLIGHT_NATIVE_SLOTS: LazyLock<Mutex<NativeSlotState>> =
    LazyLock::new(|| Mutex::new(NativeSlotState::default()));
static NATIVE_SLOTS_IDLE: Condvar = Condvar::new();

/// Serialize checkpoint/restore with the native application and rollback
/// scopes. This makes a *completed* snapshot internally consistent but does
/// NOT create a crash-durable prewrite intent when XNU mutates before record.
fn with_quiescent_native_slots<R>(snapshot: impl FnOnce() -> R) -> R {
    let mut state = IN_FLIGHT_NATIVE_SLOTS
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    while state.reconciling || !state.in_flight.is_empty() {
        state = NATIVE_SLOTS_IDLE
            .wait(state)
            .unwrap_or_else(|error| error.into_inner());
    }
    snapshot()
}

/// Scoped, nonblocking native mutation admission. It closes producer-vs-
/// producer check/write/record overlap *inside this daemon*, not PID reuse
/// inside XNU, and is NOT a durable prewrite undo or a physical ACK.
pub struct NativeActuatorSlotGuard {
    keys: Vec<(u32, u8)>,
}

impl Drop for NativeActuatorSlotGuard {
    fn drop(&mut self) {
        let mut gate = IN_FLIGHT_NATIVE_SLOTS
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        for key in &self.keys {
            gate.in_flight.remove(key);
        }
        NATIVE_SLOTS_IDLE.notify_all();
    }
}

pub fn try_begin_global_actuator_slots(
    effects: &[AppliedEffect],
    birth: (u64, u64),
) -> Option<NativeActuatorSlotGuard> {
    if effects.is_empty() || !NATIVE_UNDO_RECOVERY_VALID.load(Ordering::Acquire) {
        return None;
    }
    let mut keys: Vec<(u32, u8)> = effects
        .iter()
        .map(|effect| (effect.pid(), effect.kind()))
        .collect();
    keys.sort_unstable();
    keys.dedup();
    // Hold the in-flight lock through the ledger ownership check so a second
    // admitted writer cannot appear between the check and this reservation.
    let mut gate = IN_FLIGHT_NATIVE_SLOTS
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if gate.reconciling
        || keys.iter().any(|key| gate.in_flight.contains(key))
        || !global_actuator_slots_admit_birth(effects, birth)
    {
        return None;
    }
    gate.in_flight.extend(keys.iter().copied());
    Some(NativeActuatorSlotGuard { keys })
}

/// Exclusive scope for the periodic native rollback pass; it must not undo a
/// resource concurrently being updated by a producer holding that resource.
struct NativeReconcileGuard;

impl Drop for NativeReconcileGuard {
    fn drop(&mut self) {
        let mut gate = IN_FLIGHT_NATIVE_SLOTS
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        gate.reconciling = false;
        NATIVE_SLOTS_IDLE.notify_all();
    }
}

fn try_begin_exclusive_native_reconcile() -> Option<NativeReconcileGuard> {
    let mut gate = IN_FLIGHT_NATIVE_SLOTS
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if gate.reconciling || !gate.in_flight.is_empty() {
        return None;
    }
    gate.reconciling = true;
    Some(NativeReconcileGuard)
}

pub fn refresh_global_if_justification(
    effect: &AppliedEffect,
    ttl: Duration,
    birth: (u64, u64),
    justification: &'static str,
) -> bool {
    with_global(|ledger| ledger.refresh_if_justification(effect, ttl, birth, justification))
}

/// Observability: current ledger size.
pub fn len_global() -> usize {
    with_global(|l| l.len())
}

/// Seven bounded lookups, without cloning the complete effect ledger.
pub fn effects_for_pid_global(pid: u32) -> Vec<AppliedEffect> {
    let birth = crate::engine::daemon_helpers::pid_start_time(pid);
    with_global(|ledger| {
        (0..7)
            .filter_map(|kind| {
                ledger
                    .entries
                    .get(&(pid, kind))
                    .filter(|entry| entry.matches_birth(birth))
                    .map(|entry| entry.effect)
            })
            .collect()
    })
}

pub fn snapshot_global() -> EffectLedgerPersisted {
    with_quiescent_native_slots(|| with_global(|ledger| ledger.persisted()))
}

pub fn restore_global(persisted: EffectLedgerPersisted) -> EffectLedgerRestoreStats {
    with_quiescent_native_slots(|| {
        let (restored, stats) = EffectLedger::restore(persisted);
        with_global(|ledger| *ledger = restored);
        stats
    })
}

/// An incomplete census or failed read is not proof of process exit.
fn verify_undo_target(
    entry: LedgerEntry,
    birth: Result<(u64, u64), BirthReadError>,
    outcome: &mut ReconcileOutcome,
    retry: &mut Vec<LedgerEntry>,
) -> Option<LedgerEntry> {
    match birth {
        Ok(id) if entry.matches_birth(id) => return Some(entry),
        Err(BirthReadError::Unavailable) => {
            retain_unresolved_undo(outcome, entry, retry, ReconcileDisposition::Blocked);
        }
        Ok(_) | Err(BirthReadError::Gone) => outcome.push_receipt(ReconcileReceipt {
            effect: entry.effect,
            disposition: ReconcileDisposition::NoOp,
            parent_decision_id: entry.decision_id,
            reason: entry.reversion_reason,
        }),
    }
    None
}

fn original_native_undo_process_reclaimed(
    birth: Result<(u64, u64), BirthReadError>,
    expected: (u64, u64),
) -> bool {
    expected.0 > 0
        && match birth {
            Ok(current) => current.0 > 0 && current != expected,
            Err(BirthReadError::Gone) => true,
            Err(BirthReadError::Unavailable) => false,
        }
}

/// PID-only Darwin / memorystatus syscalls have no birth-bound process handle.
/// A first birth check at the beginning of reconcile does not license a later
/// PID write: reject independently witnessed replacement or lost identity
/// immediately before the syscall, and never certify an ACK if the owner was
/// replaced before its completion can be verified. This narrows, but cannot
/// make atomic, the kernel PID-reuse race; the caller must preserve the undo
/// entry on Blocked rather than manufacture a physical Reverted receipt.
fn guarded_pid_only_undo(
    entry: &LedgerEntry,
    mut probe: impl FnMut() -> Result<(u64, u64), BirthReadError>,
    mutate: impl FnOnce() -> (bool, Option<i32>),
) -> ReconcileDisposition {
    if !matches!(probe(), Ok(birth) if entry.matches_birth(birth)) {
        return ReconcileDisposition::Blocked;
    }
    let (accepted, errno) = mutate();
    if !matches!(probe(), Ok(birth) if entry.matches_birth(birth)) {
        return ReconcileDisposition::Blocked;
    }
    kernel_undo_disposition(accepted, errno)
}

/// Native readback on the same birth, independent of syscall acceptance.
/// A successful write is not proof that the policy actually took effect.
/// Unknown readback is Blocked (retain physical undo); a definite mismatch
/// is Failed (retry). Neither is Reverted or a causal restore ACK.
///
/// The original effect reconciler and producer-owned rapid release paths must
/// use the SAME fail-closed guard; otherwise a producer can forget the exact
/// rollback while the ledger itself would have rejected its syscall-only ACK.
/// This is still PID-only kernel I/O, not a birth-bound atomic application.
pub fn verified_pid_only_restore_with_readback(
    expected_birth: (u64, u64),
    mut probe: impl FnMut() -> Option<(u64, u64)>,
    mutate: impl FnOnce() -> (bool, Option<i32>),
    readback: impl FnOnce() -> Option<bool>,
) -> ReconcileDisposition {
    if expected_birth.0 == 0 || probe() != Some(expected_birth) {
        return ReconcileDisposition::Blocked;
    }
    let (accepted, errno) = mutate();
    if probe() != Some(expected_birth) {
        return ReconcileDisposition::Blocked;
    }
    let disposition = kernel_undo_disposition(accepted, errno);
    if disposition != ReconcileDisposition::Reverted {
        return disposition;
    }
    let observed = readback();
    if probe() != Some(expected_birth) {
        return ReconcileDisposition::Blocked;
    }
    match observed {
        Some(true) => ReconcileDisposition::Reverted,
        Some(false) => ReconcileDisposition::Failed,
        None => ReconcileDisposition::Blocked,
    }
}

/// A verified preimage on the original PID birth needs no compensating
/// write. Missing readback is not proof that the target still owns the
/// effect, and a recycled PID is never a successful no-op.
pub fn restore_pid_only_if_needed(
    expected_birth: (u64, u64),
    mut probe: impl FnMut() -> Option<(u64, u64)>,
    mutate: impl FnOnce() -> (bool, Option<i32>),
    mut readback: impl FnMut() -> Option<bool>,
) -> ReconcileDisposition {
    if expected_birth.0 == 0 || expected_birth.1 >= 1_000_000 || probe() != Some(expected_birth) {
        return ReconcileDisposition::Blocked;
    }
    match readback() {
        Some(true) if probe() == Some(expected_birth) => ReconcileDisposition::NoOp,
        Some(false) => {
            verified_pid_only_restore_with_readback(expected_birth, probe, mutate, readback)
        }
        _ => ReconcileDisposition::Blocked,
    }
}

/// Reconcile a Mach policy write/no-op against an INDEPENDENT kernel read.
/// A userspace QoS cache or a successful policy syscall is insufficient to
/// remove an outstanding physical undo. This is intentionally pure so tests
/// cannot mutate kernel state while exercising mismatches and unknowns.
fn verified_mach_restore_disposition(
    tentative: ReconcileDisposition,
    native: Option<bool>,
) -> ReconcileDisposition {
    match tentative {
        ReconcileDisposition::Reverted | ReconcileDisposition::NoOp => match native {
            Some(true) => tentative,
            Some(false) => ReconcileDisposition::Failed,
            None => ReconcileDisposition::Blocked,
        },
        disposition => disposition,
    }
}

#[cfg(test)]
fn guarded_pid_only_undo_with_readback(
    entry: &LedgerEntry,
    mut probe: impl FnMut() -> Result<(u64, u64), BirthReadError>,
    mutate: impl FnOnce() -> (bool, Option<i32>),
    readback: impl FnOnce() -> Option<bool>,
) -> ReconcileDisposition {
    verified_pid_only_restore_with_readback(
        (entry.start_sec, entry.start_usec),
        || probe().ok(),
        mutate,
        readback,
    )
}

fn publish_settled_undo(
    outcome: &mut ReconcileOutcome,
    entry: &LedgerEntry,
    disposition: ReconcileDisposition,
    retire: impl FnOnce(AppliedEffect, (u64, u64)) -> std::io::Result<()>,
) -> std::io::Result<()> {
    debug_assert!(matches!(
        disposition,
        ReconcileDisposition::Reverted | ReconcileDisposition::NoOp
    ));
    if matches!(
        entry.effect,
        AppliedEffect::Nice { .. } | AppliedEffect::Memlimit { .. }
    ) {
        retire(entry.effect, (entry.start_sec, entry.start_usec))?;
    }
    outcome.push_receipt(ReconcileReceipt {
        effect: entry.effect,
        disposition,
        parent_decision_id: entry.decision_id,
        reason: entry.reversion_reason,
    });
    outcome.reverted += u64::from(disposition == ReconcileDisposition::Reverted);
    Ok(())
}

/// getpriority legitimately returns -1 for some valid nice values;
/// clear/read errno to distinguish that value from an unavailable kernel read.
fn native_read_nice(pid: u32) -> Option<i32> {
    unsafe {
        *libc::__error() = 0;
        let nice = libc::getpriority(libc::PRIO_PROCESS, pid);
        (nice != -1 || *libc::__error() == 0).then_some(nice)
    }
}

/// The reconcile pass: drain expired entries, verify PID identity, and
/// execute each undo. Returns the number of effects actually reverted.
///
/// Call cadence: every ~30 cycles from the daemon main loop (dead weight
/// accumulates over minutes, not milliseconds — same cadence as the
/// zombie sweep). Cost is bounded: undo syscalls only for entries that
/// actually expired this window.
pub fn reconcile_global(
    foreground_pid: Option<u32>,
    qos_mgr: &Arc<Mutex<MachQoSManager>>,
) -> ReconcileOutcome {
    if !native_undo_recovery_allows_reconcile(NATIVE_UNDO_RECOVERY_VALID.load(Ordering::Acquire)) {
        // A torn/unverifiable WAL may contain a prewrite missing from the
        // periodic checkpoint. Never issue another PID-only kernel rollback
        // while that lineage is unresolved; keep every in-memory undo.
        return ReconcileOutcome::default();
    }
    // A kernel rollback would otherwise race a native producer's preimage,
    // write, independent readback and delayed ledger registration. Skip this
    // periodic sweep rather than reordering XNU mutations or deleting undo.
    let Some(_reconcile_native_guard) = try_begin_exclusive_native_reconcile() else {
        return ReconcileOutcome::default();
    };
    let expired = with_global(|l| l.drain_expired(foreground_pid));
    if expired.is_empty() {
        return ReconcileOutcome::default();
    }
    const PRIO_DARWIN_BG: libc::c_int = 0x1000;
    let mut outcome = ReconcileOutcome::default();
    let mut retry = Vec::new();
    for entry in expired {
        let pid = entry.effect.pid();
        let original_birth = (entry.start_sec, entry.start_usec);
        let observed = ProcessIdentity::probe_birth(pid);
        if matches!(
            entry.effect,
            AppliedEffect::Nice { .. } | AppliedEffect::Memlimit { .. }
        ) && original_native_undo_process_reclaimed(observed, original_birth)
        {
            if let Err(error) =
                retire_native_undo_after_confirmed_restore(entry.effect, original_birth)
            {
                tracing::warn!(
                    pid,
                    ?error,
                    "confirmed PID exit/recycle but WAL retirement failed; keeping undo"
                );
                retain_unresolved_undo(
                    &mut outcome,
                    entry,
                    &mut retry,
                    ReconcileDisposition::Blocked,
                );
                continue;
            }
        }
        let Some(mut entry) = verify_undo_target(entry, observed, &mut outcome, &mut retry) else {
            continue;
        };
        let birth = (entry.start_sec, entry.start_usec);
        let disposition = match entry.effect {
            AppliedEffect::Nice { pid, prior } => restore_pid_only_if_needed(
                birth,
                || ProcessIdentity::probe_birth(pid).ok(),
                || {
                    let rc = unsafe { libc::setpriority(libc::PRIO_PROCESS, pid, prior) };
                    (rc == 0, (rc != 0).then(|| unsafe { *libc::__error() }))
                },
                || native_read_nice(pid).map(|actual| actual == prior),
            ),
            AppliedEffect::MachTier { pid } => {
                let mut qos = qos_mgr.lock_recover();
                let (result, disposition) =
                    qos.restore_tier_audited_if(pid, SchedulingTier::Normal, || {
                        crate::engine::daemon_helpers::pid_start_time(pid) == birth
                    });
                let tentative = mach_tier_undo_disposition(
                    disposition,
                    result.mutated,
                    qos.current_tier(pid) == Some(SchedulingTier::Normal),
                );
                let native = matches!(
                    tentative,
                    ReconcileDisposition::Reverted | ReconcileDisposition::NoOp
                )
                .then(|| MachQoSManager::native_tier_is_normal_for_birth(pid, birth))
                .flatten();
                verified_mach_restore_disposition(tentative, native)
            }
            AppliedEffect::TaskQoS { pid } => {
                let mut qos = qos_mgr.lock_recover();
                let qos_outcome = qos.set_latency_and_throughput_for_birth(
                    pid,
                    crate::engine::mach_qos::LatencyTier::Default,
                    crate::engine::mach_qos::ThroughputTier::Default,
                    birth,
                );
                let protected = qos_outcome
                    .error
                    .as_deref()
                    .is_some_and(|error| error.contains("protected"));
                let tentative =
                    task_qos_undo_disposition(qos_outcome.mutated, qos_outcome.success, protected);
                let native = matches!(
                    tentative,
                    ReconcileDisposition::Reverted | ReconcileDisposition::NoOp
                )
                .then(|| MachQoSManager::native_task_qos_is_default_for_birth(pid, birth))
                .flatten();
                verified_mach_restore_disposition(tentative, native)
            }
            AppliedEffect::JetsamPriority { prior, .. } if !jetsam_prior_can_be_restored(prior) => {
                ReconcileDisposition::Blocked
            }
            AppliedEffect::JetsamPriority { pid, prior } => restore_pid_only_if_needed(
                birth,
                || ProcessIdentity::probe_birth(pid).ok(),
                || {
                    let result = crate::engine::jetsam_control::set_priority(pid, prior);
                    let errno = result
                        .as_ref()
                        .err()
                        .and_then(|error| errno_from_memorystatus(error));
                    (result.is_ok(), errno)
                },
                || crate::engine::jetsam_control::get_priority(pid).map(|actual| actual == prior),
            ),
            AppliedEffect::AppNap { pid } => {
                let mut qos = qos_mgr.lock_recover();
                let protected = qos.app_nap_release_is_protected(pid);
                let released = if protected {
                    false
                } else {
                    qos.set_app_nap_for_birth(pid, false, (entry.start_sec, entry.start_usec))
                };
                // Revalidate independently at the ledger's terminal boundary.
                // The QoS setter must already have confirmed its own release
                // before deleting its cache entry; neither cache nor syscall
                // acceptance is a physical ACK for a cold-restored ledger.
                let native = released
                    .then(|| MachQoSManager::native_app_nap_matches_for_birth(pid, birth, false))
                    .flatten();
                app_nap_verified_undo_disposition(protected, released, native)
            }
            AppliedEffect::Memlimit { pid } => restore_pid_only_if_needed(
                birth,
                || ProcessIdentity::probe_birth(pid).ok(),
                || {
                    let result = crate::engine::jetsam_control::set_memlimit(pid, 0, 0);
                    let errno = result
                        .as_ref()
                        .err()
                        .and_then(|error| errno_from_memorystatus(error));
                    (result.is_ok(), errno)
                },
                || {
                    crate::engine::jetsam_control::get_memlimit(pid)
                        .ok()
                        .map(|actual| actual.matches_nonfatal_inactive_limit(0))
                },
            ),
            AppliedEffect::DarwinBg { pid } => guarded_pid_only_undo(
                &entry,
                || ProcessIdentity::probe_birth(pid),
                || {
                    let rc = unsafe { libc::setpriority(PRIO_DARWIN_BG, pid, 0) };
                    (rc == 0, (rc != 0).then(|| unsafe { *libc::__error() }))
                },
            ),
        };
        if disposition == ReconcileDisposition::Blocked {
            retain_unresolved_undo(&mut outcome, entry, &mut retry, disposition);
            continue;
        }
        if disposition == ReconcileDisposition::Failed {
            outcome.push_receipt(ReconcileReceipt {
                effect: entry.effect,
                disposition: ReconcileDisposition::Failed,
                parent_decision_id: entry.decision_id,
                reason: entry.reversion_reason,
            });
            let first_failure = schedule_revert_retry(&mut entry);
            outcome.failed += u64::from(first_failure);
            tracing::warn!(
                pid,
                effect = ?entry.effect,
                justification = entry.justification,
                retry_attempt = entry.revert_failures,
                retry_after_secs = entry.ttl.as_secs(),
                "effect-ledger: revert failed; retry scheduled"
            );
            retry.push(entry);
            continue;
        }
        if let Err(error) = publish_settled_undo(
            &mut outcome,
            &entry,
            disposition,
            retire_native_undo_after_confirmed_restore,
        ) {
            // A verified value is not durable retirement. Keep the replay
            // obligation, even when this attempt did not need to write.
            tracing::warn!(
                pid,
                ?error,
                "native undo WAL retirement failed: keeping obligation"
            );
            retain_unresolved_undo(
                &mut outcome,
                entry,
                &mut retry,
                ReconcileDisposition::Blocked,
            );
            continue;
        }
        if disposition == ReconcileDisposition::Reverted {
            crate::engine::lse_counters::LSE_COUNTERS.inc_effect_ledger_revert();
            tracing::debug!(
                pid,
                effect = ?entry.effect,
                justification = entry.justification,
                "effect-ledger: reverted expired effect"
            );
        }
    }
    if !retry.is_empty() {
        with_global(|ledger| {
            for entry in retry {
                ledger
                    .entries
                    .entry((entry.effect.pid(), entry.effect.kind()))
                    .or_insert(entry);
            }
        });
    }
    outcome
}

fn native_undo_recovery_allows_reconcile(valid: bool) -> bool {
    valid
}

#[cfg(test)]
mod tests {
    #[test]
    fn pass21_compacted_wal_must_veto_delayed_stale_learned_state_writer() {
        let dir = tempfile::tempdir().unwrap();
        let wal_path = dir.path().join("native_undo_wal.json");
        let learned_path = dir.path().join("learned_state.json");
        let boot = 251_908;
        let birth = (87_123, 17);
        let effect = AppliedEffect::Nice {
            pid: 9_329_181,
            prior: 5,
        };
        arm_native_undo_wal_at(&wal_path, boot, effect, birth, "boost: renice -10").unwrap();
        let mut stale_ledger = EffectLedger::new();
        stale_ledger.record(effect, Duration::from_secs(30), birth, "boost: renice -10");
        let stale = stale_ledger.persist_for_boot(Some(boot));
        retire_native_undo_wal_at(&wal_path, boot, effect, birth).unwrap();
        let retired_at = load_native_undo_wal_at(&wal_path, boot).unwrap().retired[0]
            .retired_at_host_ns
            .unwrap();
        assert!(
            stale
                .captured_monotonic_ns
                .is_some_and(|ns| ns < retired_at),
            "the adversarial checkpoint really was captured BEFORE physical retirement"
        );
        let mut fresh = EffectLedger::new().persist_for_boot(Some(boot));
        fresh.captured_monotonic_ns = Some(retired_at.saturating_add(2));
        let write_learned = |ledger: &EffectLedgerPersisted| {
            crate::engine::policy_store::write_learned_state_transactional(
                &learned_path,
                &serde_json::json!({
                    "version": crate::engine::learned_state::CURRENT_SCHEMA_VERSION,
                    "effect_ledger": ledger,
                }),
                Some(0o600),
            )
        };
        write_learned(&fresh).unwrap();
        write_learned(&fresh).unwrap();
        // The physical undo capture is already held by a DIFFERENT writer
        // thread. Suspend its commit, perform durable GC, then release it.
        // This reproduces the real asynchronous writer interleaving without
        // timing-dependent sleeps or changing the installed daemon.
        let delayed_result = std::thread::scope(|scope| {
            let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<()>(0);
            let (resume_tx, resume_rx) = std::sync::mpsc::sync_channel::<()>(0);
            let path_for_writer = learned_path.clone();
            let stale_for_writer = stale.clone();
            let delayed = scope.spawn(move || {
                ready_tx.send(()).unwrap();
                resume_rx.recv().unwrap();
                crate::engine::policy_store::write_learned_state_transactional(
                    &path_for_writer,
                    &serde_json::json!({
                        "version": crate::engine::learned_state::CURRENT_SCHEMA_VERSION,
                        "effect_ledger": stale_for_writer,
                    }),
                    Some(0o600),
                )
            });
            ready_rx.recv().unwrap();
            assert_eq!(
                compact_native_undo_wal_at(&wal_path, &learned_path, boot).unwrap(),
                1
            );
            resume_tx.send(()).unwrap();
            delayed.join().unwrap()
        });
        // A delayed pre-retirement writer must NEVER rotate the old undo back
        // into either recoverable generation after its tombstone was pruned.
        assert!(delayed_result.is_err(),
            "a delayed pre-retirement writer must never rotate a stale physical undo into primary or .previous after GC");
        assert!(read_native_undo_checkpoint_exact(&learned_path)
            .unwrap()
            .entries
            .is_empty());
        assert!(read_native_undo_checkpoint_exact(
            &learned_path.with_file_name("learned_state.json.previous")
        )
        .unwrap()
        .entries
        .is_empty());
        // A legitimate later state is still permitted to commit.
        fresh.captured_monotonic_ns = Some(retired_at.saturating_add(3));
        write_learned(&fresh).unwrap();
        let mut missing_boot = fresh.clone();
        missing_boot.boot_id = None;
        missing_boot.captured_monotonic_ns = None;
        assert!(
            write_learned(&missing_boot).is_err(),
            "an unavailable OS boot clock must not erase exact physical provenance after WAL GC"
        );
        let backup_path = learned_path.with_file_name("learned_state.json.previous");
        std::fs::write(&backup_path, b"{invalid previous checkpoint").unwrap();
        assert!(write_learned(&fresh).is_ok(),
            "a legitimate fresh writer must be able to heal a corrupt fallback using an independently valid primary");
        assert!(read_native_undo_checkpoint_exact(&backup_path)
            .unwrap()
            .entries
            .is_empty());
    }

    #[test]
    fn pass21_native_wal_compaction_must_cover_previous_checkpoint_fallback_before_gc() {
        let dir = tempfile::tempdir().unwrap();
        let wal_path = dir.path().join("native_undo_wal.json");
        let ls_path = dir.path().join("learned_state.json");
        let boot = 199_455;
        let pid = 9_245_553;
        let birth = (45_109, 2);
        let effect = AppliedEffect::Nice { pid, prior: 5 };
        arm_native_undo_wal_at(&wal_path, boot, effect, birth, "boost: renice -10").unwrap();
        retire_native_undo_wal_at(&wal_path, boot, effect, birth).unwrap();
        let retirement = load_native_undo_wal_at(&wal_path, boot).unwrap().retired[0]
            .retired_at_host_ns
            .expect("native OS monotonic retirement timestamp");
        let mut checkpoint_with_old_undo = EffectLedger::new();
        checkpoint_with_old_undo.record(
            effect,
            Duration::from_secs(45),
            birth,
            "boost: renice -10",
        );
        let mut prior = checkpoint_with_old_undo.persist_for_boot(Some(boot));
        prior.captured_monotonic_ns = retirement.checked_sub(1);
        let mut next = EffectLedger::new().persist_for_boot(Some(boot));
        next.captured_monotonic_ns = Some(retirement.saturating_add(1));
        let write_checkpoint = |snapshot: &EffectLedgerPersisted| {
            crate::engine::policy_store::write_json_transactional(
                &ls_path,
                &serde_json::json!({
                    "version": crate::engine::learned_state::CURRENT_SCHEMA_VERSION,
                    "effect_ledger": snapshot,
                }),
                Some(0o600),
            )
            .unwrap();
        };
        write_checkpoint(&prior);
        write_checkpoint(&next);
        // Transactional LearnedState keeps the OLD snapshot as .previous.
        // If the newest snapshot becomes unreadable, startup can recover
        // that previous copy and resurrect A unless the WAL tombstone stays.
        assert!(ls_path
            .with_file_name("learned_state.json.previous")
            .exists());
        assert_eq!(
            compact_native_undo_wal_at(&wal_path, &ls_path, boot).unwrap(),
            0,
            "new primary alone cannot safely retire WAL while backup still contains A's undo"
        );
        assert_eq!(
            load_native_undo_wal_at(&wal_path, boot)
                .unwrap()
                .retired
                .len(),
            1
        );
        let backup = ls_path.with_file_name("learned_state.json.previous");
        std::fs::write(&backup, b"{invalid old generation").unwrap();
        assert!(compact_native_undo_wal_at(&wal_path, &ls_path, boot).is_err(),
            "unreadable backup generation must not be silently interpreted as safe for tombstone GC");
        assert_eq!(
            load_native_undo_wal_at(&wal_path, boot)
                .unwrap()
                .retired
                .len(),
            1
        );
        // Transactional writer rotates the good primary over the bad backup.
        write_checkpoint(&next);
        assert_eq!(
            compact_native_undo_wal_at(&wal_path, &ls_path, boot).unwrap(),
            1,
            "when BOTH fsynced generations prove A settled, bounded tombstone GC can proceed"
        );
        assert!(load_native_undo_wal_at(&wal_path, boot)
            .unwrap()
            .retired
            .is_empty());
    }

    #[test]
    fn pass21_native_wal_writer_must_bound_actual_pretty_disk_bytes_before_commit() {
        let mut wal = NativeUndoWal {
            schema: NATIVE_UNDO_WAL_SCHEMA,
            boot_id: 199_241,
            intents: Vec::new(),
            retired: Vec::new(),
        };
        for n in 0..6500_u32 {
            wal.intents.push(NativeUndoIntent {
                effect: AppliedEffect::Nice {
                    pid: 9_000_000 + n,
                    prior: 0,
                },
                start_sec: 74_000 + u64::from(n),
                start_usec: 10,
                owner: "b".repeat(150),
                retired_at_host_ns: None,
            });
        }
        assert!(wal.intents.len() <= MAX_NATIVE_UNDO_WAL_INTENTS);
        let compact = serde_json::to_vec(&wal).unwrap().len();
        let on_disk = serde_json::to_vec_pretty(&wal).unwrap().len();
        assert!(compact as u64 <= MAX_NATIVE_UNDO_WAL_BYTES && on_disk as u64 > MAX_NATIVE_UNDO_WAL_BYTES,
            "adversarial size boundary: compact JSON fits but the actual transactional writer exceeds load limit; compact={compact} disk={on_disk}");
        assert!(
            !native_wal_payload_fits_durable_file(&wal).unwrap(),
            "producer must veto BEFORE writing a WAL file that recovery would reject as oversized"
        );
        wal.intents.truncate(1);
        assert!(
            native_wal_payload_fits_durable_file(&wal).unwrap(),
            "a small legitimate WAL must remain writable"
        );
    }

    #[test]
    fn pass21_retired_wal_is_pruned_only_after_real_committed_later_learned_state() {
        let dir = tempfile::tempdir().unwrap();
        let wal_path = dir.path().join("native_undo_wal.json");
        let learned_path = dir.path().join("learned_state.json");
        let boot = 195_201;
        let pid = 9_240_108;
        let birth = (84_111, 9);
        let effect = AppliedEffect::Nice { pid, prior: 4 };
        arm_native_undo_wal_at(&wal_path, boot, effect, birth, "boost: renice -10").unwrap();
        retire_native_undo_wal_at(&wal_path, boot, effect, birth).unwrap();
        let pending = load_native_undo_wal_at(&wal_path, boot).unwrap();
        let retired_at = pending.retired[0]
            .retired_at_host_ns
            .expect("macOS provides an authenticated monotonic retirement stamp");
        let mut checkpoint = EffectLedger::new().persist_for_boot(Some(boot));
        checkpoint.captured_monotonic_ns = retired_at.checked_sub(1);
        crate::engine::policy_store::write_json_transactional(
            &learned_path,
            &serde_json::json!({
                "version": crate::engine::learned_state::CURRENT_SCHEMA_VERSION,
                "effect_ledger": checkpoint,
            }),
            Some(0o600),
        )
        .unwrap();
        assert_eq!(
            compact_native_undo_wal_at(&wal_path, &learned_path, boot).unwrap(),
            0,
            "even a valid fsynced checkpoint captured BEFORE retirement cannot prune"
        );
        let mut newer = EffectLedger::new().persist_for_boot(Some(boot));
        newer.captured_monotonic_ns = Some(retired_at.saturating_add(1));
        crate::engine::policy_store::write_json_transactional(
            &learned_path,
            &serde_json::json!({
                "version": crate::engine::learned_state::CURRENT_SCHEMA_VERSION,
                "effect_ledger": newer,
            }),
            Some(0o600),
        )
        .unwrap();
        assert_eq!(
            compact_native_undo_wal_at(&wal_path, &learned_path, boot).unwrap(),
            0,
            "the first post-retirement checkpoint still retains its earlier fallback generation"
        );
        // Only after a SECOND validated later checkpoint has displaced the
        // old backup may startup safely fall back without resurrecting undo.
        crate::engine::policy_store::write_json_transactional(
            &learned_path,
            &serde_json::json!({
                "version": crate::engine::learned_state::CURRENT_SCHEMA_VERSION,
                "effect_ledger": newer,
            }),
            Some(0o600),
        )
        .unwrap();
        assert_eq!(
            compact_native_undo_wal_at(&wal_path, &learned_path, boot).unwrap(),
            1,
            "both durable snapshots are now newer than physical retirement, so GC is safe"
        );
        assert!(
            load_native_undo_wal_at(&wal_path, boot)
                .unwrap()
                .retired
                .is_empty(),
            "garbage collection must itself be durably written to the WAL"
        );
        assert_eq!(
            compact_native_undo_wal_at(&wal_path, &learned_path, boot).unwrap(),
            0,
            "idempotent compaction cannot repeatedly claim a completed retirement"
        );
    }

    #[test]
    fn pass21_wal_tombstone_compaction_requires_later_durable_checkpoint_without_old_undo() {
        let boot = 199_211;
        let a = NativeUndoIntent {
            effect: AppliedEffect::Nice {
                pid: 9_235_111,
                prior: 9,
            },
            start_sec: 71_112,
            start_usec: 31,
            owner: "boost: renice -10".into(),
            retired_at_host_ns: Some(800),
        };
        let b = NativeUndoIntent {
            effect: AppliedEffect::Memlimit { pid: 9_235_112 },
            start_sec: 71_113,
            start_usec: 32,
            owner: "memory-budget: jetsam inactive limit".into(),
            retired_at_host_ns: None,
        };
        let mut wal = NativeUndoWal {
            schema: NATIVE_UNDO_WAL_SCHEMA,
            boot_id: boot,
            intents: Vec::new(),
            retired: vec![a.clone(), b.clone()],
        };
        let mut checkpoint = EffectLedger::new().persist_for_boot(Some(boot));
        checkpoint.captured_monotonic_ns = Some(700);
        assert_eq!(
            compact_retired_native_undo_after_checkpoint(&mut wal, &checkpoint, boot),
            0,
            "an older checkpoint cannot discharge a later physical retirement"
        );
        checkpoint.captured_monotonic_ns = None;
        assert_eq!(
            compact_retired_native_undo_after_checkpoint(&mut wal, &checkpoint, boot),
            0,
            "missing monotonic witness must retain tombstones"
        );
        checkpoint.captured_monotonic_ns = Some(850);
        assert_eq!(
            compact_retired_native_undo_after_checkpoint(&mut wal, &checkpoint, boot + 1),
            0,
            "a different OS boot cannot prove same-boot checkpoint ordering"
        );
        checkpoint.capacity_lost_total = 1;
        assert_eq!(
            compact_retired_native_undo_after_checkpoint(&mut wal, &checkpoint, boot),
            0,
            "a checkpoint that admitted truncation cannot justify physical tombstone GC"
        );
        checkpoint.capacity_lost_total = 0;
        let mut old_checkpoint = EffectLedger::new();
        old_checkpoint.record(
            a.effect,
            Duration::from_secs(20),
            (a.start_sec, a.start_usec),
            "boost: renice -10",
        );
        let mut snapshot_with_old_undo = old_checkpoint.persist_for_boot(Some(boot));
        snapshot_with_old_undo.captured_monotonic_ns = Some(850);
        assert_eq!(
            compact_retired_native_undo_after_checkpoint(&mut wal, &snapshot_with_old_undo, boot),
            0,
            "still-present old physical undo cannot lose its durable replay tombstone"
        );
        // Positive: correctly captured later checkpoint has no old A undo.
        assert_eq!(
            compact_retired_native_undo_after_checkpoint(&mut wal, &checkpoint, boot),
            1,
            "post-retirement durable checkpoint proves A can be compacted without resurrection"
        );
        assert_eq!(
            wal.retired,
            vec![b],
            "missing stamp on legacy B must stay conservatively retained"
        );
    }

    #[test]
    fn pass21_same_birth_new_wal_arm_cannot_inherit_retired_action_decision_id() {
        use super::*;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("native_undo_wal.json");
        let boot = 173_449_u64;
        let pid = 9_092_128;
        let birth = (92_010, 17);
        let effect = AppliedEffect::Nice { pid, prior: 6 };
        let mut stale_checkpoint = EffectLedger::new();
        stale_checkpoint.record(effect, Duration::from_secs(121), birth, "boost: renice -10");
        stale_checkpoint
            .entries
            .get_mut(&(pid, effect.kind()))
            .unwrap()
            .decision_id = Some(DecisionId(991));
        arm_native_undo_wal_at(&path, boot, effect, birth, "boost: renice -10").unwrap();
        retire_native_undo_wal_at(&path, boot, effect, birth).unwrap();
        // A different *later* treatment on the same process can have exactly
        // the same numeric nice preimage. PID+birth+kind+prior alone is not
        // proof that the old DecisionId belongs to this new XNU mutation.
        arm_native_undo_wal_at(&path, boot, effect, birth, "boost: renice -10").unwrap();
        let wal = load_native_undo_wal_at(&path, boot).unwrap();
        assert_eq!((wal.retired.len(), wal.intents.len()), (1, 1));
        assert_eq!(
            reconcile_retired_prewrite_against_checkpoint(&mut stale_checkpoint, &wal).unwrap(),
            1,
            "retired application A must not authorize prospective application B"
        );
        assert_eq!(
            merge_replayed_native_undo_intents(&mut stale_checkpoint, &wal.intents).unwrap(),
            1
        );
        let recovered = &stale_checkpoint.entries[&(pid, effect.kind())];
        assert_eq!(
            recovered.decision_id, None,
            "B's unknown XNU result must not inherit old A's exact DecisionId"
        );
        assert_eq!(recovered.ttl, Duration::ZERO);
        assert_eq!(recovered.justification, "native-prewrite:nice");
    }

    #[test]
    fn pass21_durable_undo_retirement_must_not_resurrect_from_older_learned_checkpoint() {
        use super::*;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("native_undo_wal.json");
        let boot = 173_441_u64;
        let pid = 9_092_121;
        let birth = (91_303, 99);
        let effect = AppliedEffect::Nice { pid, prior: 11 };
        let untouched = AppliedEffect::Nice {
            pid: pid + 1,
            prior: 8,
        };
        let mut checkpoint = EffectLedger::new();
        checkpoint.record(effect, Duration::from_secs(123), birth, "boost: renice -10");
        checkpoint.record(
            untouched,
            Duration::from_secs(123),
            birth,
            "boost: renice -10",
        );
        arm_native_undo_wal_at(&path, boot, effect, birth, "boost: renice -10").unwrap();
        // Restore already read back successfully and retired WAL, but daemon
        // crashes BEFORE the next LearnedState snapshot can persist removal.
        retire_native_undo_wal_at(&path, boot, effect, birth).unwrap();
        let settled = load_native_undo_wal_at(&path, boot).unwrap();
        assert!(settled.intents.is_empty());
        assert_eq!(
            settled.retired.len(),
            1,
            "durable retirement must carry an exact identity tombstone until checkpoints catch up"
        );
        assert_eq!(
            reconcile_retired_prewrite_against_checkpoint(&mut checkpoint, &settled).unwrap(),
            1,
            "restart must not re-apply stale A's undo to a live same-birth process"
        );
        assert!(!checkpoint.has_recorded_effect_slot(&effect));
        assert!(
            checkpoint.has_recorded_effect_slot(&untouched),
            "tombstone cannot erase a different physical resource"
        );
        let other_birth = (birth.0 + 1, birth.1);
        checkpoint.record(
            effect,
            Duration::from_secs(12),
            other_birth,
            "boost: renice -10",
        );
        assert_eq!(
            reconcile_retired_prewrite_against_checkpoint(&mut checkpoint, &settled).unwrap(),
            0,
            "old birth tombstone must not erase a newly owned recycled PID"
        );
        assert!(checkpoint.contains_identity(&effect, other_birth));
    }

    #[test]
    fn pass21_unknown_native_ack_must_not_commit_effect_or_reactivate_revoked_lineage() {
        use super::*;
        let mut committed = 0u32;
        for ack in [None, Some(false)] {
            assert!(!commit_verified_native_effect(true, ack, || {
                committed += 1;
                true
            }));
            assert_eq!(committed, 0,
                "readback unknown/contradicted cannot re-record an Applied owner, only its prewrite undo survives");
        }
        assert!(!commit_verified_native_effect(false, Some(true), || {
            committed += 1;
            true
        }));
        assert_eq!(
            committed, 0,
            "readback alone without actual syscall is no native treatment"
        );
        assert!(
            !commit_verified_native_effect(true, Some(true), || {
                committed += 1;
                false
            }),
            "even a native ACK cannot credit an effect without exact persisted undo owner"
        );
        assert_eq!(committed, 1);
        assert!(commit_verified_native_effect(true, Some(true), || {
            committed += 1;
            true
        }));
        assert_eq!(
            committed, 2,
            "legitimate readback+owned rollback must remain creditable"
        );
    }

    #[test]
    fn pass21_same_birth_prewrite_renewal_must_not_reactivate_revoked_effect() {
        use super::*;
        let pid = 9_091_736;
        let birth = (91_244, 0);
        for effect in [
            AppliedEffect::Nice { pid, prior: 6 },
            AppliedEffect::Memlimit { pid },
        ] {
            let mut ledger = EffectLedger::new();
            ledger.record(effect, Duration::from_secs(77), birth, "physical-owner");
            let old = ledger.entries.get_mut(&(pid, effect.kind())).unwrap();
            old.lineage_conflicted = true;
            old.previous_owner_high_water = Some(DecisionId(418));
            old.revert_failures = 3;
            let previous = old.clone();
            assert!(enroll_native_prewrite_in_ledger(&mut ledger, effect, birth));
            let after = &ledger.entries[&(pid, effect.kind())];
            assert!(after.lineage_conflicted,
                "a same-birth fsynced intention is not a NEW physical treatment or a revocation reset");
            assert_eq!(
                after.previous_owner_high_water,
                previous.previous_owner_high_water
            );
            assert_eq!(after.revert_failures, previous.revert_failures);
            assert_eq!(after.ttl, previous.ttl);
            assert_eq!(after.justification, previous.justification);
            assert!(
                !enroll_native_prewrite_in_ledger(&mut ledger, effect, (birth.0 + 1, birth.1)),
                "PID reuse must remain excluded"
            );
            let mut empty = EffectLedger::new();
            assert!(enroll_native_prewrite_in_ledger(&mut empty, effect, birth));
            assert_eq!(
                empty.entries[&(pid, effect.kind())].ttl,
                Duration::ZERO,
                "brand-new WAL intent is due for crash reconciliation"
            );
            assert_eq!(empty.entries[&(pid, effect.kind())].decision_id, None);
        }
    }

    #[test]
    fn pass21_wal_replay_must_preserve_checkpointed_revocation_ttl_and_undo_retries() {
        use super::*;
        let pid = 9_091_735;
        let birth = (91_237, 12);
        let effect = AppliedEffect::Nice { pid, prior: 9 };
        let mut ledger = EffectLedger::new();
        ledger.record(effect, Duration::from_secs(90), birth, "boost: renice -10");
        let original = ledger.entries.get_mut(&(pid, effect.kind())).unwrap();
        original.lineage_conflicted = true;
        original.previous_owner_high_water = Some(DecisionId(812));
        original.revert_failures = 2;
        original.applied_at = Instant::now() - Duration::from_secs(7);
        let saved = original.clone();
        let intent = NativeUndoIntent {
            effect,
            start_sec: birth.0,
            start_usec: birth.1,
            owner: "boost: renice -10".to_string(),
            retired_at_host_ns: None,
        };
        assert_eq!(
            merge_replayed_native_undo_intents(&mut ledger, &[intent.clone()]).unwrap(),
            1
        );
        let after = &ledger.entries[&(pid, effect.kind())];
        assert_eq!(after.effect, saved.effect);
        assert!(
            after.lineage_conflicted,
            "replaying WAL must NOT re-enable revoked causal credit"
        );
        assert_eq!(
            after.previous_owner_high_water,
            saved.previous_owner_high_water
        );
        assert_eq!(after.decision_id, saved.decision_id);
        assert_eq!(after.revert_failures, saved.revert_failures);
        assert_eq!(
            after.ttl, saved.ttl,
            "valid remaining TTL cannot become immediate due on restart"
        );
        assert_eq!(after.applied_at, saved.applied_at);
        assert_eq!(
            after.justification, saved.justification,
            "owner identity is not replaced by replay"
        );
        let mut empty = EffectLedger::new();
        assert_eq!(
            merge_replayed_native_undo_intents(&mut empty, &[intent]).unwrap(),
            1
        );
        assert_eq!(empty.entries[&(pid, effect.kind())].ttl, Duration::ZERO,
            "a WAL that lacks its checkpointed entry MUST be recovered as uncertain and immediately due");
        assert_eq!(empty.entries[&(pid, effect.kind())].decision_id, None);
    }

    #[test]
    fn pass21_corrupt_native_wal_vetoes_periodic_xnu_undo_but_not_valid_recovery() {
        assert!(
            !native_undo_recovery_allows_reconcile(false),
            "invalid WAL can hide an overlapping native write: periodic undo must not mutate or drain"
        );
        assert!(
            native_undo_recovery_allows_reconcile(true),
            "authenticated, merged native WAL allows the ordinary guarded recovery sweep"
        );
    }

    #[test]
    fn pass21_native_wal_unknown_mismatch_recycled_and_partial_restore_keep_undo() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("native_undo_wal.json");
        let boot = 102_554;
        let pid = 8_094_411;
        let birth = (44_003, 17);
        let effect = AppliedEffect::Nice { pid, prior: 8 };
        arm_native_undo_wal_at(&path, boot, effect, birth, "boost: renice -10").unwrap();
        let mut writes = 0;
        let stale = verified_pid_only_restore_with_readback(
            birth,
            || Some((birth.0 + 1, birth.1)),
            || {
                writes += 1;
                (true, None)
            },
            || Some(true),
        );
        assert_eq!(stale, ReconcileDisposition::Blocked);
        assert_eq!(writes, 0, "recycled PID cannot receive an undo syscall");
        let unknown = verified_pid_only_restore_with_readback(
            birth,
            || Some(birth),
            || {
                writes += 1;
                (true, None)
            },
            || None,
        );
        assert_eq!(unknown, ReconcileDisposition::Blocked);
        assert_eq!(read_native_undo_wal_at(&path, boot).unwrap().len(), 1);
        let contradiction = verified_pid_only_restore_with_readback(
            birth,
            || Some(birth),
            || {
                writes += 1;
                (true, None)
            },
            || Some(false),
        );
        assert_eq!(contradiction, ReconcileDisposition::Failed);
        assert_eq!(read_native_undo_wal_at(&path, boot).unwrap().len(), 1);
        let success = verified_pid_only_restore_with_readback(
            birth,
            || Some(birth),
            || {
                writes += 1;
                (true, None)
            },
            || Some(true),
        );
        assert_eq!(success, ReconcileDisposition::Reverted);
        retire_native_undo_wal_at(&path, boot, effect, birth).unwrap();
        assert!(read_native_undo_wal_at(&path, boot).unwrap().is_empty());
        assert_eq!(writes, 3);
    }

    #[test]
    fn pass21_wal_retirement_distinguishes_pid_recycle_from_unavailable_xnu_birth() {
        use super::{original_native_undo_process_reclaimed, BirthReadError};
        let a = (81_303, 9);
        assert!(
            !original_native_undo_process_reclaimed(Err(BirthReadError::Unavailable), a),
            "unknown identity cannot erase a durable physical rollback"
        );
        assert!(
            !original_native_undo_process_reclaimed(Ok(a), a),
            "still-live same birth requires physical readback before WAL retirement"
        );
        assert!(
            original_native_undo_process_reclaimed(Ok((81_304, 9)), a),
            "confirmed recycled PID no longer has A's kernel state"
        );
        assert!(
            original_native_undo_process_reclaimed(Err(BirthReadError::Gone), a),
            "definitively exited PID has no remaining kernel policy to restore"
        );
    }

    #[test]
    fn pass21_native_wal_crash_replay_reestablishes_undo_without_applied_credit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("native_undo_wal.json");
        let boot = 100_491;
        let pid = 8_087_771;
        let born = (11_331, 8);
        let effect = AppliedEffect::Nice { pid, prior: 4 };
        arm_native_undo_wal_at(&path, boot, effect, born, "boost: renice -10").unwrap();
        // Simulate process loss between XNU's accepted write and normal
        // in-memory EffectLedger::record / periodic LearnedState checkpoint.
        let intents = read_native_undo_wal_at(&path, boot).unwrap();
        let mut restored = EffectLedger::new();
        assert_eq!(
            merge_replayed_native_undo_intents(&mut restored, &intents).unwrap(),
            1,
            "durable prewrite intent must restore a *physical undo duty*, not Applied"
        );
        assert_eq!(restored.len(), 1);
        assert!(restored.contains_identity(&effect, born));
        assert_eq!(restored.entries[&(pid, effect.kind())].decision_id, None);
        assert!(restored.entries[&(pid, effect.kind())].ttl.is_zero());
        assert_eq!(
            restored.drain_expired(Some(pid)).len(),
            1,
            "even a foreground process cannot postpone uncertain crash recovery"
        );
    }

    #[test]
    fn pass21_native_wal_recycled_pid_corrupt_store_and_wrong_boot_fail_closed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("native_undo_wal.json");
        let boot = 100_492;
        let pid = 8_087_772;
        let a = (22_331, 8);
        let b = (22_332, 8);
        let nice_a = AppliedEffect::Nice { pid, prior: 6 };
        arm_native_undo_wal_at(&path, boot, nice_a, a, "boost: renice -10").unwrap();
        assert!(
            arm_native_undo_wal_at(
                &path,
                boot,
                AppliedEffect::Nice { pid, prior: 2 },
                b,
                "thread-qos fallback: nice -2"
            )
            .is_err(),
            "B must not replace A's durable native preimage"
        );
        assert!(
            arm_native_undo_wal_at(
                &path,
                boot,
                AppliedEffect::Nice { pid, prior: 3 },
                a,
                "thread-qos fallback: nice -2"
            )
            .is_ok(),
            "same owner can renew without losing first prior"
        );
        assert_eq!(
            read_native_undo_wal_at(&path, boot).unwrap()[0].effect,
            nice_a
        );
        assert!(retire_native_undo_wal_at(&path, boot, nice_a, b).is_err());
        assert_eq!(read_native_undo_wal_at(&path, boot).unwrap().len(), 1);
        assert!(
            read_native_undo_wal_at(&path, boot + 1).unwrap().is_empty(),
            "new OS boot cannot apply stale XNU preimage"
        );
        std::fs::write(&path, b"{partial").unwrap();
        assert!(
            read_native_undo_wal_at(&path, boot).is_err(),
            "malformed/torn WAL cannot silently become empty and permit more physical writes"
        );
        assert!(
            arm_native_undo_wal_at(
                &path,
                boot,
                AppliedEffect::Nice {
                    pid: pid + 1,
                    prior: 0
                },
                a,
                "boost: renice -10"
            )
            .is_err(),
            "corrupted WAL must veto even an unrelated new actuator"
        );
    }

    #[test]
    fn pass21_native_wal_is_fsynced_before_xnu_and_replays_unknown_result() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("native_undo_wal.json");
        let boot = 98_441;
        let pid = 8_074_112;
        let birth = (61_402, 7);
        let effect = AppliedEffect::Nice { pid, prior: 6 };
        let mut reached_xnu = false;
        let armed = arm_native_undo_wal_at(&path, boot, effect, birth, "boost: renice -10");
        if armed.is_ok() {
            reached_xnu = true;
        }
        assert!(
            reached_xnu,
            "valid preimage and boot may reach native setter"
        );
        let persisted = read_native_undo_wal_at(&path, boot).unwrap();
        assert_eq!(
            persisted.len(),
            1,
            "crash after durable arm but before native ACK must recover exact undo"
        );
        assert_eq!(persisted[0].effect, effect);
        assert_eq!((persisted[0].start_sec, persisted[0].start_usec), birth);
        assert_eq!(persisted[0].owner, "boost: renice -10");
        assert_eq!(persisted[0].effect.pid(), pid);
        assert!(
            !path.with_extension("tmp").is_file(),
            "committed WAL has no unfinished temp image"
        );
        assert!(retire_native_undo_wal_at(&path, boot, effect, birth).is_ok());
        assert!(
            read_native_undo_wal_at(&path, boot).unwrap().is_empty(),
            "verified undo must retire exactly the matching intent"
        );
    }

    static NATIVE_SLOT_TEST_SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn pass21_legacy_effect_record_must_not_erase_a_foreign_birth_undo() {
        use super::{AppliedEffect, EffectLedger};
        use std::time::Duration;
        let pid = 9_076_171;
        let old = (91_021, 5);
        let new = (91_022, 5);
        let original = AppliedEffect::Nice { pid, prior: 7 };
        let mut before = EffectLedger::new();
        before.record(original, Duration::from_secs(300), old, "boost: renice -10");
        let (mut recovered, stats) = EffectLedger::restore(before.persisted());
        assert_eq!(stats.restored, 1);
        recovered.record(
            AppliedEffect::Nice { pid, prior: 3 },
            Duration::from_secs(300),
            new,
            "another unguarded producer",
        );
        assert!(recovered.has_recorded_effect_slot(&original));
        assert!(
            !recovered.actuator_slots_admit_birth(&[original], new),
            "a stale/legacy producer must not delete A's physical undo by upsert"
        );
        assert!(recovered.actuator_slots_admit_birth(&[original], old));
        assert_eq!(recovered.len(), 1);
    }

    #[test]
    fn pass21_checkpoint_must_wait_for_inflight_xnu_write_and_undo_record() {
        use super::{snapshot_global, try_begin_global_actuator_slots, AppliedEffect};
        use std::sync::mpsc;
        use std::time::Duration;

        let _serial = NATIVE_SLOT_TEST_SERIAL.lock().unwrap();

        let effect = AppliedEffect::Nice {
            pid: 9_082_211,
            prior: 4,
        };
        let guard = try_begin_global_actuator_slots(&[effect], (49_022, 3)).unwrap();
        let (started_tx, started_rx) = mpsc::sync_channel::<()>(1);
        let (snapshot_tx, snapshot_rx) = mpsc::sync_channel::<()>(1);
        let worker = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            let _ = snapshot_global();
            snapshot_tx.send(()).unwrap();
        });
        started_rx.recv().unwrap();
        assert!(
            snapshot_rx.recv_timeout(Duration::from_millis(120)).is_err(),
            "a periodic checkpoint cannot cut through a pending physical write before its undo has been recorded"
        );
        drop(guard);
        assert!(snapshot_rx.recv_timeout(Duration::from_secs(2)).is_ok());
        worker.join().unwrap();
    }

    #[test]
    fn pass21_native_undo_and_applier_cannot_cross_each_others_preimage_window() {
        use super::{
            try_begin_exclusive_native_reconcile, try_begin_global_actuator_slots, AppliedEffect,
        };
        let _serial = NATIVE_SLOT_TEST_SERIAL.lock().unwrap();
        let effect = AppliedEffect::Nice {
            pid: 9_089_015,
            prior: 2,
        };
        let birth = (78_441, 9);
        let write = try_begin_global_actuator_slots(&[effect], birth).unwrap();
        assert!(
            try_begin_exclusive_native_reconcile().is_none(),
            "reconciler must skip, never drain/restore during active physical write"
        );
        drop(write);
        let undo = try_begin_exclusive_native_reconcile()
            .expect("idle native slots permit periodic recovery");
        assert!(
            try_begin_global_actuator_slots(&[effect], birth).is_none(),
            "the undo must exclude a new application before its readback/retry"
        );
        drop(undo);
        assert!(
            try_begin_global_actuator_slots(&[effect], birth).is_some(),
            "released barrier admits a healthy new action"
        );
    }

    #[test]
    fn pass21_two_interleaved_producers_cannot_both_own_same_native_slot() {
        use super::{try_begin_global_actuator_slots, AppliedEffect};
        let _serial = NATIVE_SLOT_TEST_SERIAL.lock().unwrap();
        let a = (48_001, 5);
        let b = (48_002, 5);
        let pid = 9_081_493;
        let nice = AppliedEffect::Nice { pid, prior: 7 };
        let _first = try_begin_global_actuator_slots(&[nice], a)
            .expect("first producer owns slot before readback and record");
        assert!(
            try_begin_global_actuator_slots(&[nice], b).is_none(),
            "second producer must not pass the preflight during A's pending syscall"
        );
        assert!(
            try_begin_global_actuator_slots(&[nice], a).is_none(),
            "same birth does not permit concurrent overlapping writes"
        );
        let another_kind = AppliedEffect::MachTier { pid };
        assert!(try_begin_global_actuator_slots(&[another_kind], b).is_some());
        let another_pid = AppliedEffect::Nice {
            pid: pid + 1,
            prior: 4,
        };
        assert!(try_begin_global_actuator_slots(&[another_pid], b).is_some());
    }

    #[test]
    fn pass21_recycled_pid_cannot_replace_checkpointed_nice_mach_or_task_undo() {
        let pid = 9_001_319;
        let original_birth = (77_001, 125);
        let recycled_birth = (77_002, 125);
        let nice = AppliedEffect::Nice { pid, prior: 4 };
        let tier = AppliedEffect::MachTier { pid };
        let task = AppliedEffect::TaskQoS { pid };
        let mut ledger = EffectLedger::new();
        ledger.record(
            nice,
            Duration::from_secs(30),
            original_birth,
            "boost: renice -10",
        );
        ledger.record(
            tier,
            Duration::from_secs(30),
            original_birth,
            "boost: Foreground tier",
        );
        ledger.record(
            task,
            Duration::from_secs(30),
            original_birth,
            "boost: interactive task QoS",
        );
        let (restored, restored_stats) = EffectLedger::restore(ledger.persisted());
        assert_eq!(
            restored_stats.restored, 3,
            "same boot restores the three individual physical undo duties"
        );
        assert!(
            !restored.actuator_slots_admit_birth(&[nice, tier, task], recycled_birth),
            "recycled PID must not overwrite an unresolved old undo"
        );
        assert!(
            !restored.actuator_slots_admit_birth(&[nice], recycled_birth),
            "ThreadQoS NICE fallback shares the same danger"
        );
        assert!(
            restored.actuator_slots_admit_birth(&[nice, tier, task], original_birth),
            "same-birth renewal does not strand the physical owner"
        );
        assert!(
            restored.actuator_slots_admit_birth(&[AppliedEffect::AppNap { pid }], recycled_birth),
            "unrelated unoccupied kind can still be admitted"
        );
        assert!(
            !restored.actuator_slots_admit_birth(&[nice], (0, 0)),
            "unknown birth is never an actuation lease"
        );
        assert!(restored.has_recorded_effect_slot(&nice));
        assert!(restored.has_recorded_effect_slot(&tier));
        assert!(restored.has_recorded_effect_slot(&task));
    }
    use super::*;

    fn nice(pid: u32) -> AppliedEffect {
        AppliedEffect::Nice { pid, prior: 0 }
    }

    #[test]
    fn old_migration_birth_cannot_erase_new_owner_undo_after_checkpoint_replay() {
        const OWNER: &str = "thermal: E-core migration";
        let pid = 48_123;
        let effect = AppliedEffect::MachTier { pid };
        let first = (1_000, 14);
        let reused = (1_001, 15);
        let mut effects = EffectLedger::new();
        effects.record(effect, Duration::from_secs(60), first, OWNER);
        // Only an explicit retirement of A's physical obligation may free
        // the (pid,kind) slot for B; plain record(B) no longer transfers it.
        effects.record(effect, Duration::from_secs(60), reused, OWNER);
        assert_eq!(
            effects.owner_birth_for_justification(&effect, OWNER),
            Some(first)
        );
        assert!(effects.forget_if_justification_and_birth(&effect, OWNER, first));
        effects.record(effect, Duration::from_secs(60), reused, OWNER);
        assert_eq!(
            effects.owner_birth_for_justification(&effect, OWNER),
            Some(reused)
        );
        assert!(!effects.forget_if_justification_and_birth(&effect, OWNER, first));
        assert!(effects.contains(&effect));

        let mut saved = effects.persist_for_boot(Some(771));
        saved.captured_monotonic_ns = Some(1_000_000_000);
        let (mut replay, restored) =
            EffectLedger::restore_for_boot_at(saved, Some(771), Some(1_001_000_000));
        assert_eq!(restored.restored, 1);
        assert_eq!(
            replay.owner_birth_for_justification(&effect, OWNER),
            Some(reused)
        );
        assert!(!replay.forget_if_justification_and_birth(&effect, OWNER, first));
        assert!(
            replay.contains(&effect),
            "old restore replay must retain B's physical undo"
        );
        assert!(replay.forget_if_justification_and_birth(&effect, OWNER, reused));
        assert!(
            !replay.contains(&effect),
            "exact original owner may retire its own undo"
        );
    }

    #[test]
    fn pid_only_physical_undo_checks_birth_again_at_native_seam_and_after_completion() {
        use std::cell::Cell;
        let pid = std::process::id();
        let expected = ProcessIdentity::probe_birth(pid).expect("native current PID birth");
        let mut ledger = EffectLedger::new();
        ledger.record(
            nice(pid),
            Duration::from_secs(20),
            expected,
            "boost: renice -10",
        );
        let entry = ledger.entries[&(pid, nice(pid).kind())].clone();
        let replacement = (expected.0.saturating_add(1), expected.1);

        let writes = Cell::new(0);
        assert_eq!(
            guarded_pid_only_undo(
                &entry,
                || Ok(expected),
                || {
                    writes.set(writes.get() + 1);
                    (true, None)
                },
            ),
            ReconcileDisposition::Reverted,
        );
        assert_eq!(writes.get(), 1, "stable birth executes one authorized undo");

        assert_eq!(
            guarded_pid_only_undo(
                &entry,
                || Ok(replacement),
                || {
                    writes.set(writes.get() + 1);
                    (true, None)
                }
            ),
            ReconcileDisposition::Blocked,
        );
        assert_eq!(writes.get(), 1, "reused PID cannot pass native seam");
        assert_eq!(
            guarded_pid_only_undo(
                &entry,
                || Err(BirthReadError::Unavailable),
                || {
                    writes.set(writes.get() + 1);
                    (true, None)
                }
            ),
            ReconcileDisposition::Blocked,
        );
        assert_eq!(writes.get(), 1, "missing native birth forbids the write");

        let reads = Cell::new(0);
        assert_eq!(
            guarded_pid_only_undo(
                &entry,
                || {
                    reads.set(reads.get() + 1);
                    Ok(if reads.get() == 1 {
                        expected
                    } else {
                        replacement
                    })
                },
                || {
                    writes.set(writes.get() + 1);
                    (true, None)
                },
            ),
            ReconcileDisposition::Blocked,
        );
        assert_eq!(
            writes.get(),
            2,
            "post-syscall identity loss cannot certify Reverted"
        );
        assert!(
            ledger.entries.contains_key(&(pid, nice(pid).kind())),
            "loss of causal/identity authority never deletes the pending physical undo"
        );
    }

    #[test]
    fn an_unreadable_jetsam_prior_is_not_a_restored_band() {
        assert!(!jetsam_prior_can_be_restored(-1));
        assert!(jetsam_prior_can_be_restored(0));
        assert!(jetsam_prior_can_be_restored(9));
    }

    #[test]
    fn a_blocked_mach_tier_cache_is_not_a_confirmed_undo() {
        use crate::engine::mach_qos::QoSAuditDisposition;
        assert_eq!(
            mach_tier_undo_disposition(QoSAuditDisposition::Blocked, false, true),
            ReconcileDisposition::Blocked
        );
        assert_eq!(
            task_qos_undo_disposition(false, false, true),
            ReconcileDisposition::Blocked
        );
        assert_eq!(
            task_qos_undo_disposition(true, true, false),
            ReconcileDisposition::Reverted
        );
        assert_eq!(
            task_qos_undo_disposition(false, true, false),
            ReconcileDisposition::NoOp
        );
        assert_eq!(
            task_qos_undo_disposition(false, false, false),
            ReconcileDisposition::Failed
        );
        assert_eq!(
            mach_tier_undo_disposition(QoSAuditDisposition::Failed, false, true),
            ReconcileDisposition::Failed
        );
        assert_eq!(
            mach_tier_undo_disposition(QoSAuditDisposition::NoOp, false, false),
            ReconcileDisposition::Failed
        );
        assert_eq!(
            mach_tier_undo_disposition(QoSAuditDisposition::NoOp, false, true),
            ReconcileDisposition::Blocked
        );
        assert_eq!(
            mach_tier_undo_disposition(QoSAuditDisposition::Applied, true, false),
            ReconcileDisposition::Reverted
        );
        assert_eq!(
            mach_tier_undo_disposition(QoSAuditDisposition::Applied, false, true),
            ReconcileDisposition::Failed
        );
    }

    #[test]
    fn a_permission_refusal_is_not_a_failed_undo() {
        assert_eq!(
            app_nap_undo_disposition(true, false),
            ReconcileDisposition::Blocked
        );
        assert_eq!(
            app_nap_undo_disposition(true, true),
            ReconcileDisposition::Blocked
        );
        assert_eq!(
            app_nap_undo_disposition(false, true),
            ReconcileDisposition::Reverted
        );
        assert_eq!(
            app_nap_undo_disposition(false, false),
            ReconcileDisposition::Failed
        );
        assert_eq!(
            errno_from_memorystatus("memorystatus_control SET_PRIORITY pid=7 priority=9: errno=1"),
            Some(libc::EPERM)
        );
        assert_eq!(
            errno_from_memorystatus(
                "memorystatus_control SET_MEMLIMIT pid=7 active=0MB inactive=0MB: errno=13"
            ),
            Some(libc::EACCES)
        );
        assert_eq!(
            errno_from_memorystatus("memorystatus_control SET_PRIORITY pid=7 priority=9: errno=10"),
            Some(10)
        );
        assert_eq!(
            kernel_undo_disposition(false, Some(libc::EPERM)),
            ReconcileDisposition::Blocked
        );
        assert_eq!(
            kernel_undo_disposition(false, Some(libc::EACCES)),
            ReconcileDisposition::Blocked
        );
        assert_eq!(
            kernel_undo_disposition(false, Some(10)),
            ReconcileDisposition::Failed
        );
        assert_eq!(
            kernel_undo_disposition(false, None),
            ReconcileDisposition::Failed
        );
        assert_eq!(
            kernel_undo_disposition(true, Some(libc::EPERM)),
            ReconcileDisposition::Reverted
        );
        assert!(memorystatus_permission_refusal(
            "memorystatus_control SET_PRIORITY pid=7 priority=9: errno=1"
        ));
        assert_eq!(
            memorystatus_errno("memorystatus_control SET_PRIORITY pid=7 priority=9: errno=1"),
            Some(libc::EPERM)
        );
        assert_eq!(
            memorystatus_errno("memorystatus_control SET_PRIORITY pid=7 priority=9: errno=10"),
            Some(10)
        );
        assert_eq!(memorystatus_errno("jetsam restore failed"), None);
        assert!(memorystatus_permission_refusal(
            "memorystatus_control SET_MEMLIMIT pid=7 active=0MB inactive=0MB: errno=13"
        ));
        assert!(!memorystatus_permission_refusal(
            "memorystatus_control SET_PRIORITY pid=7 priority=9: errno=10"
        ));
        assert!(!memorystatus_permission_refusal("jetsam restore failed"));
    }

    #[test]
    fn app_nap_syscall_success_without_native_readback_cannot_retire_undo() {
        // This was red before the production fix: the old terminal path
        // returned Reverted when only the kernel syscall reported success.
        let required_verdict = app_nap_verified_undo_disposition(false, true, None);
        assert_eq!(
            required_verdict,
            ReconcileDisposition::Blocked,
            "unreadable policy must preserve App Nap physical undo"
        );
        assert_eq!(
            app_nap_verified_undo_disposition(false, true, Some(false)),
            ReconcileDisposition::Failed,
            "contradictory XNU policy is not successful restoration"
        );
        assert_eq!(
            app_nap_verified_undo_disposition(false, true, Some(true)),
            ReconcileDisposition::Reverted,
            "same-birth independently verified unsuppressed state permits closing undo"
        );
        assert_eq!(
            app_nap_verified_undo_disposition(true, false, Some(true)),
            ReconcileDisposition::Blocked,
            "protected targets cannot be reconciled by a stale readback"
        );
        assert_eq!(
            app_nap_verified_undo_disposition(false, false, Some(true)),
            ReconcileDisposition::Failed,
            "physical policy without an accepted restorative step is not its ACK"
        );
    }

    #[test]
    fn app_nap_unknown_readback_keeps_exact_undo_after_cold_checkpoint_replay() {
        const OWNER: &str = "wake-storm/llm: app-nap suppression";
        let effect = AppliedEffect::AppNap { pid: 48_211 };
        let birth = (3_100, 70);
        let mut ledger = EffectLedger::new();
        ledger.record(effect, Duration::from_secs(60), birth, OWNER);
        let mut serialized = ledger.persist_for_boot(Some(871));
        serialized.captured_monotonic_ns = Some(6_000_000_000);
        let wire = serde_json::to_vec(&serialized).unwrap();
        let persisted = serde_json::from_slice(&wire).unwrap();
        let (mut recovered, stats) =
            EffectLedger::restore_for_boot_at(persisted, Some(871), Some(6_010_000_000));
        assert_eq!(stats.restored, 1);
        assert_eq!(
            recovered.owner_birth_for_justification(&effect, OWNER),
            Some(birth)
        );
        for native in [None, Some(false)] {
            assert_ne!(
                app_nap_verified_undo_disposition(false, true, native),
                ReconcileDisposition::Reverted
            );
            assert!(
                recovered.contains(&effect),
                "unverified restore retains undo"
            );
        }
        assert!(!recovered.forget_if_justification_and_birth(
            &effect,
            OWNER,
            (birth.0 + 1, birth.1),
        ));
        assert!(recovered.contains(&effect), "recycled PID cannot remove it");
        assert_eq!(
            app_nap_verified_undo_disposition(false, true, Some(true)),
            ReconcileDisposition::Reverted
        );
        assert!(recovered.forget_if_justification_and_birth(&effect, OWNER, birth));
        assert!(!recovered.contains(&effect));
    }

    #[test]
    fn reused_pid_within_the_same_second_cannot_own_or_extend_a_rollback() {
        let mut ledger = EffectLedger::new();
        let effect = nice(42);
        ledger.record(effect, DEFAULT_TTL, (123, 0), "owner");
        assert!(!ledger.contains_identity(&effect, (123, 1)));
        assert!(!ledger.refresh_nice(42, Duration::ZERO, (123, 1)));
        assert!(!ledger.refresh_if_justification(&effect, Duration::ZERO, (123, 1), "owner"));
        assert!(ledger.contains_identity(&effect, (123, 0)));
    }

    #[test]
    fn rollback_checkpoint_requires_the_original_boot_and_explicit_microseconds() {
        let mut ledger = EffectLedger::new();
        let effect = nice(42);
        ledger.record(effect, Duration::ZERO, (123, 0), "owner");
        let saved = ledger.persist_for_boot(Some(10));
        for current in [None, Some(11)] {
            let (restored, stats) = EffectLedger::restore_for_boot(saved.clone(), current);
            assert!(restored.is_empty());
            assert_eq!(stats.rejected, 1);
        }
        let mut legacy = serde_json::to_value(&saved).unwrap();
        legacy["entries"][0]
            .as_object_mut()
            .unwrap()
            .remove("start_usec");
        let (restored, stats) =
            EffectLedger::restore_for_boot(serde_json::from_value(legacy).unwrap(), Some(10));
        assert!(restored.is_empty());
        assert_eq!(stats.rejected, 1);

        let (mut restored, stats) = EffectLedger::restore_for_boot(saved, Some(10));
        assert_eq!(stats.restored, 1);
        let entry = restored.drain_expired(None).pop().unwrap();
        assert!(entry.matches_birth((123, 0)));
        assert!(!entry.matches_birth((123, 1)));
    }

    #[test]
    fn reconcile_receipt_preserves_effect_family_and_pid() {
        let receipt = ReconcileReceipt {
            effect: AppliedEffect::Memlimit { pid: 42 },
            disposition: ReconcileDisposition::Reverted,
            parent_decision_id: Some(DecisionId(7)),
            reason: ReversionReason::TtlExpired,
        };

        assert_eq!(receipt.action_key(), "memorystatus:effect_reconcile");
        assert_eq!(receipt.target(), "pid:42");
        assert_eq!(receipt.parent_decision_id, Some(DecisionId(7)));
    }

    #[test]
    fn expiry_reason_survives_retry_and_checkpoint_without_guessing_legacy() {
        use crate::engine::decision_ledger::ReversionReason;
        let mut ledger = EffectLedger::new();
        ledger.record(nice(42), Duration::ZERO, (5, 0), "regression is only prose");
        assert!(ledger.drain_expired(Some(42)).is_empty());
        let mut entry = ledger.drain_expired(None).pop().unwrap();
        assert_eq!(entry.reversion_reason, ReversionReason::TtlExpired);
        schedule_revert_retry(&mut entry);
        ledger.entries.insert((42, 0), entry);
        let state = ledger.persisted();
        let (restored, _) = EffectLedger::restore(state);
        assert_eq!(
            restored.entries[&(42, 0)].reversion_reason,
            ReversionReason::TtlExpired
        );
        let mut legacy = serde_json::to_value(restored.persisted()).unwrap();
        legacy["entries"][0]
            .as_object_mut()
            .unwrap()
            .remove("reversion_reason");
        legacy["entries"][0]["remaining_ttl_millis"] = 0.into();
        let (mut restored, _) = EffectLedger::restore(serde_json::from_value(legacy).unwrap());
        assert_eq!(
            restored.drain_expired(None)[0].reversion_reason,
            ReversionReason::Unknown
        );
    }

    #[test]
    fn pid_only_readback_must_confirm_physical_restore_and_stable_birth() {
        use std::cell::Cell;
        let mut ledger = EffectLedger::new();
        ledger.record(nice(501), DEFAULT_TTL, (123, 456), "boost: renice -10");
        let entry = ledger.entries[&(501, 0)].clone();
        let writes = Cell::new(0);
        let reads = Cell::new(0);
        let check = |physical: Option<bool>, late_pid_reuse: bool| {
            let probes = Cell::new(0);
            guarded_pid_only_undo_with_readback(
                &entry,
                || {
                    probes.set(probes.get() + 1);
                    Ok(if late_pid_reuse && probes.get() == 3 {
                        (124, 456)
                    } else {
                        (123, 456)
                    })
                },
                || {
                    writes.set(writes.get() + 1);
                    (true, None)
                },
                || {
                    reads.set(reads.get() + 1);
                    physical
                },
            )
        };
        assert_eq!(check(Some(true), false), ReconcileDisposition::Reverted);
        assert_eq!(check(Some(false), false), ReconcileDisposition::Failed);
        assert_eq!(check(None, false), ReconcileDisposition::Blocked);
        assert_eq!(check(Some(true), true), ReconcileDisposition::Blocked);
        assert_eq!(writes.get(), 4);
        assert_eq!(reads.get(), 4);
        assert!(
            ledger.contains(&nice(501)),
            "no readback may erase the physical undo"
        );
        let mut ghost_reads = 0;
        assert_eq!(
            guarded_pid_only_undo_with_readback(
                &entry,
                || Ok((123, 456)),
                || (false, Some(libc::EPERM)),
                || {
                    ghost_reads += 1;
                    Some(true)
                },
            ),
            ReconcileDisposition::Blocked,
        );
        assert_eq!(
            ghost_reads, 0,
            "a failed syscall cannot borrow an old cached readback"
        );
    }

    #[test]
    fn reversible_effect_keeps_decision_lineage_across_checkpoint() {
        let mut ledger = EffectLedger::new();
        ledger.record(
            nice(901_011),
            Duration::from_secs(60),
            (42, 0),
            "boost: renice -10",
        );
        assert_eq!(
            ledger.bind_decision_lineage("boost:Editor", "Editor:pid:901011", DecisionId(777),),
            1
        );

        let persisted = ledger.persisted();
        let (restored, stats) = EffectLedger::restore(persisted);
        assert_eq!(stats.restored, 1);
        assert_eq!(
            restored
                .entries
                .get(&(901_011, 0))
                .and_then(|entry| entry.decision_id),
            Some(DecisionId(777)),
            "bounded DecisionLedger history may roll over while the reversible effect is still live"
        );
    }

    #[test]
    fn reapplication_fences_old_applied_receipt_after_checkpoint_without_erasing_undo() {
        use crate::engine::decision_ledger::{
            ActuatorDecisionEvent, ActuatorDecisionOutcome, CycleDecisionEvents, DecisionLedger,
        };
        let pid = std::process::id();
        let birth = ProcessIdentity::probe_birth(pid).expect("native local PID birth");
        let mut decision_book = DecisionLedger::new();
        let make_events = |cycle| {
            let mut events = CycleDecisionEvents::default();
            events.push(ActuatorDecisionEvent::local(
                "thermal_interrupt:mach_tier_background",
                format!("Worker:pid:{pid}"),
                cycle,
                ActuatorDecisionOutcome::Applied,
                "resource-interrupt-main-loop",
                "Mach background tier applied",
            ));
            events
        };
        let mut original_events = make_events(5);
        let old = decision_book
            .ingest_cycle_events(&mut original_events)
            .remove(0);
        let mut effects = EffectLedger::new();
        let effect = AppliedEffect::MachTier { pid };
        effects.record(effect, DEFAULT_TTL, birth, "thermal: E-core migration");
        assert_eq!(effects.bind_resolved_decision_lineage(&[old.clone()]), 1);
        assert_eq!(
            effects.entries[&(pid, effect.kind())].decision_id,
            Some(old.id)
        );
        effects.record(effect, DEFAULT_TTL, birth, "thermal: E-core migration");
        assert_eq!(effects.entries[&(pid, effect.kind())].decision_id, None);
        assert_eq!(
            effects.entries[&(pid, effect.kind())].previous_owner_high_water,
            Some(old.id)
        );
        let (mut restored, stats) =
            EffectLedger::restore_for_boot(effects.persist_for_boot(Some(77)), Some(77));
        assert_eq!(stats.restored, 1);
        assert_eq!(restored.bind_resolved_decision_lineage(&[old.clone()]), 0);
        assert_eq!(restored.entries[&(pid, effect.kind())].decision_id, None);
        let mut next_events = make_events(9);
        let next = decision_book
            .ingest_cycle_events(&mut next_events)
            .remove(0);
        assert!(next.id.0 > old.id.0);
        assert_eq!(restored.bind_resolved_decision_lineage(&[next.clone()]), 1);
        assert_eq!(restored.bind_resolved_decision_lineage(&[old]), 0);
        assert_eq!(
            restored.entries[&(pid, effect.kind())].decision_id,
            Some(next.id)
        );
        restored
            .entries
            .get_mut(&(pid, effect.kind()))
            .unwrap()
            .applied_at = Instant::now() - DEFAULT_TTL - Duration::from_secs(1);
        let due = restored.drain_expired(None);
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].decision_id, Some(next.id));
        assert_eq!(due[0].effect, effect, "physical undo remains due");
    }

    #[test]
    fn boost_binds_every_effect_it_created_without_stealing_other_owners() {
        let pid = 901_012;
        let mut ledger = EffectLedger::new();
        ledger.record(
            AppliedEffect::Nice { pid, prior: 0 },
            Duration::from_secs(60),
            (42, 0),
            "boost: renice -10",
        );
        ledger.record(
            AppliedEffect::MachTier { pid },
            Duration::from_secs(60),
            (42, 0),
            "boost: Foreground tier",
        );
        ledger.record(
            AppliedEffect::TaskQoS { pid },
            Duration::from_secs(60),
            (42, 0),
            "boost: interactive task QoS",
        );
        ledger.record(
            AppliedEffect::AppNap { pid },
            Duration::from_secs(60),
            (42, 0),
            "another-owner",
        );

        assert_eq!(
            ledger.bind_decision_lineage("boost:Editor", "Editor:pid:901012", DecisionId(778)),
            3
        );
        for kind in 0..=2 {
            assert_eq!(
                ledger
                    .entries
                    .get(&(pid, kind))
                    .and_then(|entry| entry.decision_id),
                Some(DecisionId(778))
            );
        }
        assert_eq!(
            ledger
                .entries
                .get(&(pid, 4))
                .and_then(|entry| entry.decision_id),
            None,
            "an unrelated reversible effect for the same PID keeps its own lineage"
        );
        assert_eq!(
            ledger.bind_decision_lineage(
                "thread_qos:Editor:interactive",
                "Editor:pid:901012",
                DecisionId(779),
            ),
            0,
            "a later ThreadQoS decision must not steal Boost-owned effects"
        );
    }

    #[test]
    fn thermal_interrupt_terminal_episode_binds_lineage_through_the_common_resolved_path() {
        let pid = std::process::id();
        let birth = ProcessIdentity::probe_birth(pid).expect("native local PID birth");
        let mut effects = EffectLedger::new();
        effects.record(
            AppliedEffect::MachTier { pid },
            Duration::from_secs(60),
            birth,
            "thermal: E-core migration",
        );
        effects.record(
            AppliedEffect::TaskQoS { pid },
            Duration::from_secs(60),
            birth,
            "another-owner",
        );

        let mut cycle = crate::engine::decision_ledger::CycleDecisionEvents::default();
        cycle.push(
            crate::engine::decision_ledger::ActuatorDecisionEvent::local(
                "thermal_interrupt:mach_tier_background",
                format!("Worker:pid:{pid}"),
                7,
                crate::engine::decision_ledger::ActuatorDecisionOutcome::Applied,
                "resource-interrupt-main-loop",
                "Mach background tier applied",
            ),
        );
        let mut decisions = crate::engine::decision_ledger::DecisionLedger::new();
        let resolved = decisions.ingest_cycle_events(&mut cycle);
        let decision_id = resolved[0].id;

        assert_eq!(effects.bind_resolved_decision_lineage(&resolved), 1);
        assert_eq!(
            effects
                .entries
                .get(&(pid, AppliedEffect::MachTier { pid }.kind()))
                .and_then(|entry| entry.decision_id),
            Some(decision_id)
        );
        assert_eq!(
            effects
                .entries
                .get(&(pid, AppliedEffect::TaskQoS { pid }.kind()))
                .and_then(|entry| entry.decision_id),
            None
        );

        let (restored, _) = EffectLedger::restore(effects.persisted());
        assert_eq!(
            restored
                .entries
                .get(&(pid, AppliedEffect::MachTier { pid }.kind()))
                .and_then(|entry| entry.decision_id),
            Some(decision_id)
        );
    }

    #[test]
    fn effect_lineage_refuses_wrong_terminal_or_future_receipt_before_and_after_restore() {
        use crate::engine::decision_ledger::{
            ActuatorDecisionEvent, ActuatorDecisionOutcome, CycleDecisionEvents, DecisionLedger,
        };
        let pid = std::process::id();
        let birth = ProcessIdentity::probe_birth(pid).expect("native local PID birth");
        let effect = AppliedEffect::MachTier { pid };
        let mut decision_events = CycleDecisionEvents::default();
        decision_events.push(ActuatorDecisionEvent::local(
            "thermal_interrupt:mach_tier_background",
            format!("Worker:pid:{pid}"),
            12,
            ActuatorDecisionOutcome::Applied,
            "resource-interrupt-main-loop",
            "Mach background tier applied",
        ));
        let mut ledger = DecisionLedger::new();
        let original = ledger.ingest_cycle_events(&mut decision_events).remove(0);
        assert!(original.coherent_terminal_receipt());
        let mk_effects = || {
            let mut effects = EffectLedger::new();
            effects.record(
                effect,
                Duration::from_secs(60),
                birth,
                "thermal: E-core migration",
            );
            effects
        };
        for error in 0..4 {
            let mut invalid = original.clone();
            match error {
                0 => invalid.envelope.lifecycle = DecisionLifecycle::Blocked,
                1 => {
                    invalid.envelope.receipt.as_mut().unwrap().disposition =
                        ExecutionDisposition::Reverted
                }
                2 => {
                    invalid.settled_cycle =
                        original.envelope.receipt.as_ref().unwrap().observed_cycle - 1
                }
                _ => invalid.envelope.id = DecisionId(original.id.0 + 1),
            }
            let mut effects = mk_effects();
            assert_eq!(
                effects.bind_resolved_decision_lineage(&[invalid.clone()]),
                0
            );
            let (mut recovered, _) = EffectLedger::restore(effects.persisted());
            assert_eq!(recovered.bind_resolved_decision_lineage(&[invalid]), 0);
            assert_eq!(recovered.entries[&(pid, effect.kind())].decision_id, None);
            assert_eq!(
                recovered.bind_resolved_decision_lineage(&[original.clone()]),
                1
            );
            assert_eq!(
                recovered.entries[&(pid, effect.kind())].decision_id,
                Some(original.id)
            );
        }
    }

    #[test]
    fn resolved_boost_lineage_refuses_recycled_pid_and_nonbroker_origin() {
        use crate::engine::audit_types::DecisionReason;
        use crate::engine::decision_ledger::{
            ActuatorDecisionOutcome, CycleDecisionEvents, DecisionLedger,
        };
        use crate::engine::execute_actions::decision_event_for_root_action_from;
        use crate::engine::types::RootAction;
        let pid = 901_099;
        let effect = AppliedEffect::Nice { pid, prior: 5 };
        let action = RootAction::BoostProcess {
            pid,
            name: "Editor".into(),
            reason: "native-test".into(),
            decision_reason: DecisionReason::CausalInference,
            start_sec: 42,
            start_usec: 123,
        };
        let mut events = CycleDecisionEvents::default();
        let mut applied = decision_event_for_root_action_from(
            &action,
            ActuatorDecisionOutcome::Applied,
            "actuation-broker",
            "simulated receipt".into(),
        );
        applied.set_cycle(10);
        events.push(applied);
        let mut decisions = DecisionLedger::new();
        let episodes = decisions.ingest_cycle_events(&mut events);
        assert_eq!(episodes.len(), 1);

        let mut effects = EffectLedger::new();
        effects.record(
            effect,
            Duration::from_secs(12),
            (41, 123),
            "boost: renice -10",
        );
        assert_eq!(effects.bind_resolved_decision_lineage(&episodes), 0);
        assert!(effects
            .entries
            .get(&(pid, effect.kind()))
            .unwrap()
            .decision_id
            .is_none());

        // An identical PID is insufficient; the exact birth must also match.
        assert!(effects.forget_if_justification_and_birth(
            &effect,
            "boost: renice -10",
            (41, 123),
        ), "the old test owner must be explicitly retired before a different birth can own its slot");
        effects.record(
            effect,
            Duration::from_secs(12),
            (42, 123),
            "boost: renice -10",
        );
        assert_eq!(effects.bind_resolved_decision_lineage(&episodes), 1);
        assert_eq!(
            effects
                .entries
                .get(&(pid, effect.kind()))
                .unwrap()
                .decision_id,
            Some(episodes[0].id)
        );

        let mut untrusted = CycleDecisionEvents::default();
        let mut fake = decision_event_for_root_action_from(
            &action,
            ActuatorDecisionOutcome::Applied,
            "imported-source",
            "not a locally executed broker receipt".into(),
        );
        fake.set_cycle(11);
        untrusted.push(fake);
        let fake_episode = decisions.ingest_cycle_events(&mut untrusted);
        effects
            .entries
            .get_mut(&(pid, effect.kind()))
            .unwrap()
            .decision_id = None;
        assert_eq!(effects.bind_resolved_decision_lineage(&fake_episode), 0);

        assert_eq!(effects.bind_resolved_decision_lineage(&episodes), 1);
        effects
            .entries
            .get_mut(&(pid, effect.kind()))
            .unwrap()
            .applied_at = Instant::now() - Duration::from_secs(13);
        let expired = effects.drain_expired(None);
        assert_eq!(expired.len(), 1, "boost TTL expires without a reboost");
        assert_eq!(expired[0].decision_id, Some(episodes[0].id));
        assert_eq!(expired[0].reversion_reason, ReversionReason::TtlExpired);
        assert!(effects.is_empty(), "TTL entry drained exactly once");
    }

    #[test]
    fn conflicting_and_duplicate_receipts_cannot_steal_effect_rollback_lineage() {
        use crate::engine::decision_ledger::{
            ActuatorDecisionEvent, ActuatorDecisionOutcome, CycleDecisionEvents, DecisionLedger,
        };
        let pid = std::process::id();
        let birth = ProcessIdentity::probe_birth(pid).expect("native local PID birth");
        let effect = AppliedEffect::MachTier { pid };
        let mut effects = EffectLedger::new();
        effects.record(
            effect,
            Duration::from_secs(60),
            birth,
            "thermal: E-core migration",
        );
        let mut events = CycleDecisionEvents::default();
        assert!(events.push(ActuatorDecisionEvent::local(
            "thermal_interrupt:mach_tier_background",
            format!("Worker:pid:{pid}"),
            11,
            ActuatorDecisionOutcome::Applied,
            "resource-interrupt-main-loop",
            "Mach background tier applied",
        )));
        let mut ledger = DecisionLedger::new();
        let original = ledger.ingest_cycle_events(&mut events);
        assert_eq!(effects.bind_resolved_decision_lineage(&original), 1);
        let first_id = original[0].id;

        let mut forged = original[0].clone();
        forged.id = DecisionId(first_id.0 + 1);
        forged.envelope.id = forged.id;
        forged.envelope.empirical_conflict = true;
        assert_eq!(effects.bind_resolved_decision_lineage(&[forged.clone()]), 0);
        forged.envelope.empirical_conflict = false;
        forged.envelope.receipt.as_mut().unwrap().receipt_id = 0;
        assert_eq!(effects.bind_resolved_decision_lineage(&[forged.clone()]), 0);
        forged.envelope.receipt.as_mut().unwrap().receipt_id = 1;
        forged.envelope.receipt.as_mut().unwrap().disposition = ExecutionDisposition::NoOp;
        assert_eq!(effects.bind_resolved_decision_lineage(&[forged.clone()]), 0);
        forged.envelope.receipt.as_mut().unwrap().disposition = ExecutionDisposition::Applied;
        // Exact local Applied is not enough to steal an effect bound to its
        // previously observed parent; real reapplication must record anew.
        assert_eq!(effects.bind_resolved_decision_lineage(&[forged.clone()]), 0);
        assert_eq!(
            effects.entries[&(pid, effect.kind())].decision_id,
            Some(first_id)
        );
        let (restored, _) = EffectLedger::restore(effects.persisted());
        assert_eq!(
            restored.entries[&(pid, effect.kind())].decision_id,
            Some(first_id)
        );

        effects.record(
            effect,
            Duration::from_secs(60),
            birth,
            "thermal: E-core migration",
        );
        assert_eq!(effects.entries[&(pid, effect.kind())].decision_id, None);
        assert_eq!(effects.bind_resolved_decision_lineage(&[forged]), 1);
        assert_eq!(
            effects.entries[&(pid, effect.kind())].decision_id,
            Some(DecisionId(first_id.0 + 1))
        );
    }

    #[test]
    fn late_same_decision_conflict_poison_survives_checkpoint_and_keeps_physical_undo() {
        use crate::engine::decision_ledger::{
            ActuatorDecisionEvent, ActuatorDecisionOutcome, CycleDecisionEvents, DecisionLedger,
        };
        let pid = std::process::id();
        let birth = ProcessIdentity::probe_birth(pid).expect("native local PID birth");
        let effect = AppliedEffect::MachTier { pid };
        let mut events = CycleDecisionEvents::default();
        events.push(ActuatorDecisionEvent::local(
            "thermal_interrupt:mach_tier_background",
            format!("Worker:pid:{pid}"),
            11,
            ActuatorDecisionOutcome::Applied,
            "resource-interrupt-main-loop",
            "Mach background tier applied",
        ));
        let mut ledger = DecisionLedger::new();
        let original = ledger.ingest_cycle_events(&mut events).remove(0);
        assert!(original.coherent_terminal_receipt());
        for case in 0..3 {
            let mut effects = EffectLedger::new();
            effects.record(
                effect,
                Duration::from_secs(60),
                birth,
                "thermal: E-core migration",
            );
            assert_eq!(
                effects.bind_resolved_decision_lineage(&[original.clone()]),
                1
            );
            let mut late = original.clone();
            match case {
                0 => late.envelope.empirical_conflict = true,
                1 => late.envelope.lifecycle = DecisionLifecycle::Blocked,
                _ => {
                    late.settled_cycle =
                        original.envelope.receipt.as_ref().unwrap().observed_cycle - 1
                }
            }
            assert_eq!(effects.bind_resolved_decision_lineage(&[late]), 0);
            let entry = &effects.entries[&(pid, effect.kind())];
            assert_eq!(entry.decision_id, None);
            assert!(entry.lineage_conflicted);
            assert_eq!(
                effects.bind_resolved_decision_lineage(&[original.clone()]),
                0
            );
            assert_eq!(
                effects.bind_decision_lineage(
                    "thermal_interrupt:mach_tier_background",
                    &format!("Worker:pid:{pid}"),
                    original.id
                ),
                0,
            );
            let serialized = serde_json::to_string(&effects.persisted()).unwrap();
            let (mut recovered, stats) =
                EffectLedger::restore(serde_json::from_str(&serialized).unwrap());
            assert_eq!(stats.restored, 1);
            assert!(recovered.entries[&(pid, effect.kind())].lineage_conflicted);
            assert_eq!(
                recovered.bind_resolved_decision_lineage(&[original.clone()]),
                0
            );
            // Revoking untrusted causal lineage cannot erase a still-applied
            // physical kernel effect or suppress its independent TTL undo.
            recovered
                .entries
                .get_mut(&(pid, effect.kind()))
                .unwrap()
                .applied_at = Instant::now() - Duration::from_secs(61);
            let expired = recovered.drain_expired(None);
            assert_eq!(expired.len(), 1);
            assert_eq!(expired[0].decision_id, None);
            assert_eq!(expired[0].effect, effect);
            assert_eq!(expired[0].reversion_reason, ReversionReason::TtlExpired);
            assert!(recovered.is_empty());
        }
        // A fresh native reapplication records a new effect owner, without
        // allowing the poisoned historical original to rebind its old scope.
        let mut effects = EffectLedger::new();
        effects.record(
            effect,
            Duration::from_secs(60),
            birth,
            "thermal: E-core migration",
        );
        assert_eq!(
            effects.bind_resolved_decision_lineage(&[original.clone()]),
            1
        );
        let mut conflict = original.clone();
        conflict.envelope.empirical_conflict = true;
        effects.bind_resolved_decision_lineage(&[conflict]);
        effects.record(
            effect,
            Duration::from_secs(60),
            birth,
            "thermal: E-core migration",
        );
        assert!(!effects.entries[&(pid, effect.kind())].lineage_conflicted);
        let mut new_events = CycleDecisionEvents::default();
        new_events.push(ActuatorDecisionEvent::local(
            "thermal_interrupt:mach_tier_background",
            format!("Worker:pid:{pid}"),
            12,
            ActuatorDecisionOutcome::Applied,
            "resource-interrupt-main-loop",
            "Mach background tier applied",
        ));
        let new_owner = ledger.ingest_cycle_events(&mut new_events).remove(0);
        assert_ne!(new_owner.id, original.id);
        assert_eq!(
            effects.bind_resolved_decision_lineage(&[new_owner.clone()]),
            1
        );
        assert_eq!(
            effects.entries[&(pid, effect.kind())].decision_id,
            Some(new_owner.id)
        );
    }

    #[test]
    fn record_refreshes_ttl_on_reapply() {
        let mut l = EffectLedger::new();
        l.record(nice(901_001), Duration::from_secs(1), (42, 0), "test");
        // Backdate, then re-record — the refresh must reset the clock.
        if let Some(e) = l.entries.get_mut(&(901_001, 0)) {
            e.applied_at = Instant::now() - Duration::from_secs(5);
        }
        l.record(nice(901_001), Duration::from_secs(60), (42, 0), "test");
        let drained = l.drain_expired(None);
        assert!(drained.is_empty(), "refreshed entry must not expire");
        assert_eq!(l.len(), 1);
    }

    #[test]
    fn revert_retry_counts_once_and_backs_off_after_three_attempts() {
        let mut entry = LedgerEntry {
            effect: nice(901_009),
            applied_at: Instant::now(),
            ttl: DEFAULT_TTL,
            start_sec: 42,
            start_usec: 0,
            justification: "test".to_string(),
            revert_failures: 0,
            decision_id: None,
            previous_owner_high_water: None,
            lineage_conflicted: false,
            reversion_reason: ReversionReason::Unknown,
        };

        assert!(schedule_revert_retry(&mut entry));
        assert_eq!(entry.ttl, REVERT_RETRY_TTL);
        assert!(!schedule_revert_retry(&mut entry));
        assert_eq!(entry.ttl, REVERT_RETRY_TTL);
        assert!(!schedule_revert_retry(&mut entry));
        assert_eq!(entry.ttl, REVERT_SLOW_RETRY_TTL);
    }

    #[test]
    fn layered_nice_undo_preserves_baseline_only_for_the_same_live_ownership() {
        let mut ledger = EffectLedger::new();
        let pid = 49;
        let first = (1234, 5);
        let nice = |prior| AppliedEffect::Nice { pid, prior };
        ledger.record(nice(0), DEFAULT_TTL, first, "thread-qos fallback: nice -2");
        ledger.record(nice(-2), Duration::from_secs(9), first, "boost: renice -10");
        let entry = &ledger.entries[&(pid, 0)];
        assert_eq!(entry.effect, nice(0));
        assert_eq!(entry.justification, "boost: renice -10");
        assert_eq!(entry.ttl, Duration::from_secs(9));
        let (mut ledger, stats) =
            EffectLedger::restore_for_boot(ledger.persist_for_boot(Some(7)), Some(7));
        assert_eq!(stats.restored, 1);
        assert_eq!(ledger.entries[&(pid, 0)].effect, nice(0));
        ledger.record(nice(6), DEFAULT_TTL, (1234, 6), "new process");
        assert_eq!(ledger.entries[&(pid, 0)].effect, nice(0));
        assert!(
            ledger.forget_if_justification_and_birth(&nice(0), "boost: renice -10", first,),
            "the old incarnation must be retired before B can own a new preimage"
        );
        ledger.record(nice(6), DEFAULT_TTL, (1234, 6), "new process");
        assert_eq!(ledger.entries[&(pid, 0)].effect, nice(6));
        ledger.forget(&nice(6));
        ledger.record(nice(4), DEFAULT_TTL, (1234, 6), "new ownership");
        assert_eq!(ledger.entries[&(pid, 0)].effect, nice(4));
    }

    #[test]
    fn refresh_nice_preserves_original_prior_value() {
        let mut ledger = EffectLedger::new();
        ledger.record(
            AppliedEffect::Nice {
                pid: 901_007,
                prior: 5,
            },
            Duration::from_secs(1),
            (42, 0),
            "test",
        );

        assert!(ledger.refresh_nice(901_007, Duration::from_secs(60), (42, 0)));
        let entry = ledger.entries.get(&(901_007, 0)).expect("nice entry");
        assert_eq!(
            entry.effect,
            AppliedEffect::Nice {
                pid: 901_007,
                prior: 5
            }
        );
        assert_eq!(entry.ttl, Duration::from_secs(60));
    }

    #[test]
    fn persisted_round_trip_preserves_all_effect_variants_ttl_identity_and_retry_state() {
        let mut ledger = EffectLedger::new();
        let effects = [
            AppliedEffect::Nice {
                pid: 910_001,
                prior: 4,
            },
            AppliedEffect::MachTier { pid: 910_002 },
            AppliedEffect::TaskQoS { pid: 910_003 },
            AppliedEffect::JetsamPriority {
                pid: 910_004,
                prior: 9,
            },
            AppliedEffect::AppNap { pid: 910_005 },
            AppliedEffect::Memlimit { pid: 910_006 },
            AppliedEffect::DarwinBg { pid: 910_007 },
        ];
        for (index, effect) in effects.into_iter().enumerate() {
            ledger.record(
                effect,
                Duration::from_secs(120 + index as u64),
                (1_000 + index as u64, 0),
                "persist-test-owner",
            );
        }
        let retry_key = (910_003, AppliedEffect::TaskQoS { pid: 910_003 }.kind());
        let retry = ledger.entries.get_mut(&retry_key).unwrap();
        retry.revert_failures = 2;
        retry.applied_at = Instant::now() - Duration::from_secs(10);

        let encoded = serde_json::to_vec(&ledger.persisted()).unwrap();
        let persisted: EffectLedgerPersisted = serde_json::from_slice(&encoded).unwrap();
        let (restored, stats) = EffectLedger::restore(persisted);

        assert_eq!(stats.restored, 7);
        assert_eq!(stats.rejected, 0);
        assert_eq!(restored.len(), 7);
        for (index, effect) in effects.into_iter().enumerate() {
            let entry = restored
                .entries
                .get(&(effect.pid(), effect.kind()))
                .expect("effect survives restart");
            assert_eq!(entry.effect, effect);
            assert_eq!(entry.start_sec, 1_000 + index as u64);
            assert_eq!(entry.justification, "persist-test-owner");
        }
        let retry = restored.entries.get(&retry_key).unwrap();
        assert_eq!(retry.revert_failures, 2);
        assert!(retry.ttl <= Duration::from_secs(113));
        assert!(retry.ttl >= Duration::from_secs(108));
    }

    #[test]
    fn expired_effect_restores_due_instead_of_refreshing_full_ttl() {
        let mut ledger = EffectLedger::new();
        let effect = AppliedEffect::Memlimit { pid: 920_001 };
        ledger.record(effect, Duration::from_secs(1), (77, 0), "expired-owner");
        ledger
            .entries
            .get_mut(&(920_001, effect.kind()))
            .unwrap()
            .applied_at = Instant::now() - Duration::from_secs(5);

        let (mut restored, stats) = EffectLedger::restore(ledger.persisted());
        assert_eq!(stats.restored, 1);
        let drained = restored.drain_expired(None);
        assert_eq!(drained.len(), 1);
        assert_eq!(drained[0].effect, effect);
        assert_eq!(drained[0].start_sec, 77);
    }

    #[test]
    fn same_boot_checkpoint_downtime_never_renews_original_physical_undo_deadline() {
        let mut ledger = EffectLedger::new();
        let effect = AppliedEffect::Memlimit { pid: 920_123 };
        ledger.record(
            effect,
            Duration::from_secs(10),
            (77, 123),
            "memory-budget: jetsam inactive limit",
        );
        let mut persisted = ledger.persist_for_boot(Some(444));
        persisted.captured_monotonic_ns = Some(10_000_000_000);
        let (recovered, stats) =
            EffectLedger::restore_for_boot_at(persisted.clone(), Some(444), Some(17_000_000_000));
        assert_eq!(stats.restored, 1);
        assert_eq!(stats.rejected, 0);
        let remaining = recovered.entries[&(920_123, effect.kind())].ttl;
        assert!(remaining <= Duration::from_secs(3));
        assert!(remaining > Duration::from_millis(2_900));
        let (mut overdue, stats) =
            EffectLedger::restore_for_boot_at(persisted.clone(), Some(444), Some(30_000_000_000));
        assert_eq!(stats.restored, 1);
        assert_eq!(
            overdue.drain_expired(None).len(),
            1,
            "still owe original physical undo"
        );
        // A legacy schema, missing clock, reverse clock or reboot may not
        // reconstruct a new five-minute-old effect's TTL at restart.
        for saved_clock in [None, Some(10_000_000_000)] {
            let mut legacy = persisted.clone();
            legacy.captured_monotonic_ns = saved_clock;
            let (mut due, stats) = EffectLedger::restore_for_boot_at(
                legacy,
                Some(444),
                saved_clock.map(|_| 9_000_000_000),
            );
            assert_eq!(stats.restored, 1);
            assert_eq!(due.drain_expired(None).len(), 1);
        }
        let (wrong_boot, stats) =
            EffectLedger::restore_for_boot_at(persisted, Some(445), Some(17_000_000_000));
        assert!(wrong_boot.is_empty());
        assert_eq!(stats.rejected, 1);
    }

    #[test]
    fn memory_budget_receipt_cannot_parent_markov_jetsam_or_recycled_pid_undo() {
        use crate::engine::decision_ledger::{
            ActuatorDecisionEvent, ActuatorDecisionOutcome, CycleDecisionEvents, DecisionLedger,
        };
        let pid = std::process::id();
        let birth =
            ProcessIdentity::probe_birth(pid).expect("same-boot test PID with native birth");
        let old_birth = (birth.0.saturating_sub(1).max(1), birth.1);
        let mut effects = EffectLedger::new();
        effects.record(
            AppliedEffect::JetsamPriority { pid, prior: 5 },
            Duration::from_secs(20),
            old_birth,
            "markov coalition pre-warm: jetsam FOREGROUND",
        );
        effects.record(
            AppliedEffect::Memlimit { pid },
            Duration::from_secs(60),
            birth,
            "memory-budget: jetsam inactive limit",
        );
        let mut ledger = DecisionLedger::new();
        let mut events = CycleDecisionEvents::default();
        events.push(ActuatorDecisionEvent::local(
            "memorystatus:memory_budget",
            format!("Renderer:pid:{pid}"),
            40,
            ActuatorDecisionOutcome::Applied,
            "memory-budget",
            "inactive_limit_mb=1024",
        ));
        let resolved = ledger.ingest_cycle_events(&mut events);
        assert_eq!(effects.bind_resolved_decision_lineage(&resolved), 1);
        assert_eq!(effects.entries[&(pid, 5)].decision_id, Some(resolved[0].id));
        assert_eq!(effects.entries[&(pid, 3)].decision_id, None);
        // A matching Markov issuer still cannot attach an old process
        // incarnation: PID equality alone is not physical identity.
        events.push(ActuatorDecisionEvent::local(
            "markov_prewarm:jetsam",
            format!("Renderer:pid:{pid}"),
            41,
            ActuatorDecisionOutcome::Applied,
            "focus-markov",
            "foreground jetsam band applied",
        ));
        let markov = ledger.ingest_cycle_events(&mut events);
        assert_eq!(effects.bind_resolved_decision_lineage(&markov), 0);
        assert!(effects.entries[&(pid, 3)].decision_id.is_none());
        // The same real birth and matching emitter may restore its own
        // local undo lineage AFTER the fixture explicitly retires the old
        // PID birth's obligation; this is NOT an ActuationBroker RootAction.
        assert!(effects.forget_if_justification_and_birth(
            &AppliedEffect::JetsamPriority { pid, prior: 5 },
            "markov coalition pre-warm: jetsam FOREGROUND",
            old_birth,
        ));
        effects.record(
            AppliedEffect::JetsamPriority { pid, prior: 5 },
            Duration::from_secs(20),
            birth,
            "markov coalition pre-warm: jetsam FOREGROUND",
        );
        assert_eq!(effects.bind_resolved_decision_lineage(&markov), 1);
        assert_eq!(effects.entries[&(pid, 3)].decision_id, Some(markov[0].id));
        assert_eq!(effects.entries[&(pid, 5)].decision_id, Some(resolved[0].id));
    }

    #[test]
    fn drain_respects_ttl_and_foreground() {
        let mut l = EffectLedger::new();
        l.record(nice(901_002), Duration::from_secs(0), (7, 0), "test");
        // Foreground exclusion holds even when expired.
        assert!(l.drain_expired(Some(901_002)).is_empty());
        // Non-foreground expired entry drains exactly once.
        let d = l.drain_expired(None);
        assert_eq!(d.len(), 1);
        assert_eq!(d[0].start_sec, 7);
        assert!(l.drain_expired(None).is_empty());
    }

    #[test]
    fn restored_markov_lease_expires_even_while_foreground_but_other_owners_do_not() {
        let pid = 901_203;
        let mut original = EffectLedger::new();
        original.record(
            AppliedEffect::JetsamPriority { pid, prior: 2 },
            Duration::ZERO,
            (77, 0),
            "markov coalition pre-warm: jetsam FOREGROUND",
        );
        original.record(
            AppliedEffect::MachTier { pid },
            Duration::ZERO,
            (77, 0),
            "markov coalition pre-warm: Foreground tier",
        );
        original.record(
            AppliedEffect::TaskQoS { pid },
            Duration::ZERO,
            (77, 0),
            "markov coalition pre-warm: interactive task QoS",
        );
        let (mut restored, stats) = EffectLedger::restore(original.persisted());
        assert_eq!(stats.restored, 3);
        let mut expired = restored.drain_expired(Some(pid));
        expired.sort_by_key(|entry| entry.effect.kind());
        assert_eq!(
            expired.len(),
            3,
            "the missing in-memory lease cannot extend Markov TTL"
        );
        assert!(restored.is_empty());

        let mut ordinary = EffectLedger::new();
        ordinary.record(
            AppliedEffect::MachTier { pid },
            Duration::ZERO,
            (77, 0),
            "non-markov foreground owner",
        );
        assert!(ordinary.drain_expired(Some(pid)).is_empty());
        assert_eq!(ordinary.len(), 1);
    }

    #[test]
    fn upsert_key_is_pid_plus_kind() {
        let mut l = EffectLedger::new();
        l.record(nice(901_003), DEFAULT_TTL, (1, 0), "a");
        l.record(
            AppliedEffect::MachTier { pid: 901_003 },
            DEFAULT_TTL,
            (1, 0),
            "b",
        );
        l.record(
            AppliedEffect::TaskQoS { pid: 901_003 },
            DEFAULT_TTL,
            (1, 0),
            "c",
        );
        assert_eq!(l.len(), 3, "different kinds for same pid coexist");
        l.record(nice(901_003), DEFAULT_TTL, (1, 0), "a2");
        assert_eq!(l.len(), 3, "same (pid, kind) upserts");
    }

    #[test]
    fn unknown_birth_retains_every_undo_but_exit_or_reuse_retires_it() {
        let pid = 49;
        let birth = (51, 3);
        for effect in [
            nice(pid),
            AppliedEffect::MachTier { pid },
            AppliedEffect::TaskQoS { pid },
            AppliedEffect::JetsamPriority { pid, prior: 3 },
            AppliedEffect::AppNap { pid },
            AppliedEffect::Memlimit { pid },
            AppliedEffect::DarwinBg { pid },
        ] {
            let mut ledger = EffectLedger::new();
            ledger.record(effect, Duration::ZERO, birth, "ordinary owner");
            let mut entry = ledger.drain_expired(None).pop().unwrap();
            entry.decision_id = Some(DecisionId(7));
            let mut out = ReconcileOutcome::default();
            let mut retry = Vec::new();
            assert!(verify_undo_target(
                entry,
                Err(BirthReadError::Unavailable),
                &mut out,
                &mut retry
            )
            .is_none());
            assert_eq!(out.receipts[0].disposition, ReconcileDisposition::Blocked);
            assert_eq!(out.failed + out.reverted, 0);
            let entry = retry.pop().unwrap();
            assert_eq!(entry.ttl, REVERT_RETRY_TTL);
            assert_eq!(entry.decision_id, Some(DecisionId(7)));
            for id in [Err(BirthReadError::Gone), Ok((birth.0, birth.1 + 1))] {
                assert!(verify_undo_target(entry.clone(), id, &mut out, &mut retry).is_none());
                assert_eq!(
                    out.receipts.last().unwrap().disposition,
                    ReconcileDisposition::NoOp
                );
                assert!(retry.is_empty());
            }
            let verified = verify_undo_target(entry, Ok(birth), &mut out, &mut retry).unwrap();
            assert_eq!(verified.effect, effect);
            assert_eq!(out.receipts.len(), 3);
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn kernel_birth_probe_distinguishes_an_exited_child_from_unavailable() {
        assert!(ProcessIdentity::probe_birth(std::process::id()).is_ok());
        assert_eq!(
            ProcessIdentity::probe_birth(0),
            Err(BirthReadError::Unavailable)
        );
        let mut child = std::process::Command::new("/usr/bin/true").spawn().unwrap();
        child.wait().unwrap();
        assert_eq!(
            ProcessIdentity::probe_birth(child.id()),
            Err(BirthReadError::Gone)
        );
    }

    #[test]
    fn forget_removes_without_undo() {
        let mut l = EffectLedger::new();
        let e = nice(901_006);
        l.record(e, DEFAULT_TTL, (1, 0), "t");
        l.forget(&e);
        assert!(l.is_empty());
    }

    #[test]
    fn conditional_forget_preserves_newer_owner() {
        let mut ledger = EffectLedger::new();
        let effect = AppliedEffect::MachTier { pid: 901_008 };
        ledger.record(effect, DEFAULT_TTL, (1, 0), "new-owner");

        assert!(!ledger.forget_if_justification(&effect, "old-owner"));
        assert!(!ledger.is_owned_by(&effect, "old-owner"));
        assert_eq!(ledger.len(), 1);
        assert!(ledger.is_owned_by(&effect, "new-owner"));
        assert!(!ledger.refresh_if_justification(
            &effect,
            Duration::from_secs(1),
            (1, 0),
            "old-owner"
        ));
        assert!(!ledger.refresh_if_justification(
            &effect,
            Duration::from_secs(1),
            (2, 0),
            "new-owner"
        ));
        assert!(ledger.refresh_if_justification(
            &effect,
            Duration::from_secs(1),
            (1, 0),
            "new-owner"
        ));
        assert!(ledger.forget_if_justification(&effect, "new-owner"));
        assert!(ledger.is_empty());
    }

    #[test]
    fn contains_detects_effect_kind_conflicts() {
        let mut ledger = EffectLedger::new();
        let tier = AppliedEffect::MachTier { pid: 901_010 };
        let task = AppliedEffect::TaskQoS { pid: 901_010 };
        ledger.record(tier, DEFAULT_TTL, (1, 0), "tier-owner");

        assert!(ledger.contains(&tier));
        assert!(!ledger.contains(&task));
        ledger.forget(&tier);
        assert!(!ledger.contains(&tier));
    }

    /// Strangler-fig phase-2: the memory-budget tracker migrated its memlimit
    /// reversal into the ledger. Prove the Memlimit variant survives a full
    /// round trip — record → expire/drain (the reconcile slow path) → gone,
    /// and record → forget (the bespoke recovered-pid fast revert) → gone.
    /// A miss here would leak a kernel memlimit that jetsam later enforces as a
    /// background EXC_RESOURCE kill (the exact ratchet the migration closes).
    #[test]
    fn memlimit_records_and_reconciles_round_trip() {
        let mut l = EffectLedger::new();
        let e = AppliedEffect::Memlimit { pid: 901_007 };
        assert_eq!(e.pid(), 901_007);

        // Slow path: record with zero TTL, drain (the reconcile undo source).
        l.record(
            e,
            Duration::from_secs(0),
            (55, 0),
            "memory-budget: jetsam inactive limit",
        );
        assert_eq!(l.len(), 1, "memlimit recorded");
        let drained = l.drain_expired(None);
        assert_eq!(drained.len(), 1, "expired memlimit drains for undo");
        assert!(matches!(
            drained[0].effect,
            AppliedEffect::Memlimit { pid: 901_007 }
        ));
        assert_eq!(drained[0].start_sec, 55, "PID-identity guard preserved");
        assert!(l.is_empty(), "drained entry removed — no double undo");

        // Fast path: record, then forget (producer reverted it itself).
        l.record(
            e,
            DEFAULT_TTL,
            (55, 0),
            "memory-budget: jetsam inactive limit",
        );
        assert_eq!(l.len(), 1);
        l.forget(&e);
        assert!(l.is_empty(), "forget drops the entry without a second undo");

        // Memlimit coexists with other kinds for the same pid (upsert key).
        l.record(e, DEFAULT_TTL, (55, 0), "m");
        l.record(nice(901_007), DEFAULT_TTL, (55, 0), "n");
        assert_eq!(
            l.len(),
            2,
            "Memlimit and Nice for same pid are distinct keys"
        );
    }

    /// Strangler-fig phase-2 (cont.): App-Nap and the thermal E-core
    /// migration (MachTier / DarwinBg) now register a TTL backstop via the
    /// same chokepoints (mach_qos::set_app_nap, thermal_interrupt::
    /// migrate_to_ecores). Prove each variant round-trips — record →
    /// drain (reconcile slow path) → gone, and record → forget (the explicit
    /// per-cycle release / thermal-clear fast path) → gone. A miss leaks an
    /// App-Nap suppression or an E-core demotion across a daemon restart.
    #[test]
    fn appnap_and_thermal_migration_round_trip() {
        let mut l = EffectLedger::new();
        let nap = AppliedEffect::AppNap { pid: 901_011 };
        let tier = AppliedEffect::MachTier { pid: 901_011 };
        let bg = AppliedEffect::DarwinBg { pid: 901_012 };
        assert_eq!(nap.pid(), 901_011);

        // Slow path: zero-TTL record drains for the reconcile undo.
        l.record(
            nap,
            Duration::from_secs(0),
            (77, 0),
            "wake-storm/llm: app-nap suppression",
        );
        let drained = l.drain_expired(None);
        assert_eq!(drained.len(), 1, "expired app-nap drains for release");
        assert!(matches!(
            drained[0].effect,
            AppliedEffect::AppNap { pid: 901_011 }
        ));
        assert!(l.is_empty(), "drained entry removed — no double release");

        // Fast path: record then forget (set_app_nap(false) / thermal recover).
        l.record(nap, DEFAULT_TTL, (77, 0), "x");
        l.forget(&nap);
        assert!(
            l.is_empty(),
            "forget drops app-nap without a second release"
        );

        // App-Nap and a thermal MachTier demotion of the SAME pid are
        // distinct ledger keys (different effect kinds) — both must survive.
        l.record(nap, DEFAULT_TTL, (77, 0), "nap");
        l.record(tier, DEFAULT_TTL, (77, 0), "thermal: E-core migration");
        l.record(bg, DEFAULT_TTL, (88, 0), "thermal: E-core migration");
        assert_eq!(
            l.len(),
            3,
            "AppNap + MachTier (same pid) + DarwinBg are distinct"
        );
        // Thermal recover() forgets BOTH possible migration kinds per pid.
        l.forget(&tier);
        l.forget(&AppliedEffect::DarwinBg { pid: 901_011 }); // no-op: absent
        assert_eq!(
            l.len(),
            2,
            "MachTier dropped; AppNap + the other DarwinBg remain"
        );
    }

    /// Silent-telemetry-death guard: the reconcile undo bumps
    /// `effect_ledger_reverts_total`, mirrored onto RuntimeMetrics with
    /// `#[serde(default)]`. Prove the counter survives a JSON round trip from
    /// an OLDER payload that lacks the field (deserializes to 0, not an error).
    #[test]
    fn effect_ledger_revert_counter_serde_default_survives_old_payload() {
        // Serialize a full default, then STRIP the migration counter to emulate
        // an older runtime_metrics.json written before the field existed.
        let mut v = serde_json::to_value(crate::engine::types::RuntimeMetrics::default())
            .expect("serialize default");
        let obj = v.as_object_mut().expect("object");
        assert!(
            obj.remove("effect_ledger_reverts_total").is_some(),
            "field must be present pre-strip (renamed/dropped = telemetry death)"
        );
        let m: crate::engine::types::RuntimeMetrics = serde_json::from_value(v)
            .expect("old payload missing the field must default, not fail");
        assert_eq!(
            m.effect_ledger_reverts_total, 0,
            "absent field defaults to 0"
        );

        // And a populated value survives a full re-serialize round trip.
        let m2 = crate::engine::types::RuntimeMetrics {
            effect_ledger_reverts_total: 7,
            ..Default::default()
        };
        let json = serde_json::to_string(&m2).expect("serialize");
        let back: crate::engine::types::RuntimeMetrics =
            serde_json::from_str(&json).expect("deserialize");
        assert_eq!(back.effect_ledger_reverts_total, 7);
    }

    #[test]
    fn producer_and_ledger_share_native_pid_restore_readback_without_erasing_undo_on_failure() {
        let birth = (100_u64, 27_u64);
        let mut writes = 0;
        let verified = verified_pid_only_restore_with_readback(
            birth,
            || Some(birth),
            || {
                writes += 1;
                (true, None)
            },
            || Some(true),
        );
        assert_eq!(verified, ReconcileDisposition::Reverted);
        assert_eq!(writes, 1);

        for (readback, expected) in [
            (Some(false), ReconcileDisposition::Failed),
            (None, ReconcileDisposition::Blocked),
        ] {
            assert_eq!(
                verified_pid_only_restore_with_readback(
                    birth,
                    || Some(birth),
                    || (true, None),
                    || readback,
                ),
                expected,
            );
        }
        let mut probes = 0;
        let never_write = verified_pid_only_restore_with_readback(
            birth,
            || Some((200, 27)),
            || {
                probes += 1;
                (true, None)
            },
            || Some(true),
        );
        assert_eq!(never_write, ReconcileDisposition::Blocked);
        assert_eq!(probes, 0);
        for fail_on_probe in [2_u8, 3] {
            let mut reads = 0_u8;
            let disposition = verified_pid_only_restore_with_readback(
                birth,
                || {
                    reads += 1;
                    (reads != fail_on_probe).then_some(birth)
                },
                || (true, None),
                || Some(true),
            );
            assert_eq!(disposition, ReconcileDisposition::Blocked);
        }
        assert_eq!(
            verified_pid_only_restore_with_readback(
                birth,
                || Some(birth),
                || (false, Some(libc::EPERM)),
                || Some(true),
            ),
            ReconcileDisposition::Blocked,
            "a blocked syscall cannot be promoted by a prior cached readback"
        );
        assert_eq!(
            verified_pid_only_restore_with_readback(
                birth,
                || Some(birth),
                || (false, Some(libc::EIO)),
                || Some(true),
            ),
            ReconcileDisposition::Failed
        );

        // A later same-family physical application remains a mandatory undo,
        // even if an earlier producer's independent readback succeeded.
        let effect = AppliedEffect::Nice {
            pid: 8123,
            prior: 0,
        };
        let mut ledger = EffectLedger::new();
        ledger.record(
            effect,
            DEFAULT_TTL,
            birth,
            "acceleration lease: nice fallback",
        );
        assert!(ledger.contains(&effect));
        assert_eq!(verified, ReconcileDisposition::Reverted);
        assert!(
            ledger.contains(&effect),
            "producer did not erase live ledger entry"
        );
    }

    #[test]
    fn mach_policy_recovery_requires_independent_native_readback_not_cached_noop() {
        for tentative in [ReconcileDisposition::Reverted, ReconcileDisposition::NoOp] {
            assert_eq!(
                verified_mach_restore_disposition(tentative, Some(true)),
                tentative
            );
            assert_eq!(
                verified_mach_restore_disposition(tentative, Some(false)),
                ReconcileDisposition::Failed,
                "a userspace Normal cache cannot contradict XNU readback",
            );
            assert_eq!(
                verified_mach_restore_disposition(tentative, None),
                ReconcileDisposition::Blocked,
                "unknown native policy cannot discharge the pending undo",
            );
        }
        assert_eq!(
            verified_mach_restore_disposition(ReconcileDisposition::Failed, Some(true)),
            ReconcileDisposition::Failed,
            "stale readback cannot forgive a failed current syscall"
        );
        assert_eq!(
            verified_mach_restore_disposition(ReconcileDisposition::Blocked, Some(true)),
            ReconcileDisposition::Blocked
        );
    }

    #[test]
    fn restore_pid_only_if_needed_skips_write_when_preimage_matches_and_fails_closed() {
        let birth = (100, 42);
        // Already at preimage: zero writes, verified NoOp.
        let mut writes = 0;
        let disposition = restore_pid_only_if_needed(
            birth,
            || Some(birth),
            || {
                writes += 1;
                (true, None)
            },
            || Some(true),
        );
        assert_eq!(disposition, ReconcileDisposition::NoOp);
        assert_eq!(writes, 0);

        // Drift detected, write succeeds, independent readback confirms restore.
        let mut writes = 0;
        let mut reads = 0;
        let disposition = restore_pid_only_if_needed(
            birth,
            || Some(birth),
            || {
                writes += 1;
                (true, None)
            },
            || {
                reads += 1;
                Some(reads >= 2)
            },
        );
        assert_eq!(disposition, ReconcileDisposition::Reverted);
        assert_eq!(writes, 1);
        assert_eq!(reads, 2);

        // Unknown readback before write: Blocked, zero writes.
        let mut writes = 0;
        let disposition = restore_pid_only_if_needed(
            birth,
            || Some(birth),
            || {
                writes += 1;
                (true, None)
            },
            || None,
        );
        assert_eq!(disposition, ReconcileDisposition::Blocked);
        assert_eq!(writes, 0);

        // Recycled/changed PID birth right after preimage readback: Blocked, zero writes.
        let mut probes = 0;
        let mut writes = 0;
        let disposition = restore_pid_only_if_needed(
            birth,
            || {
                probes += 1;
                if probes == 1 {
                    Some(birth)
                } else {
                    Some((101, 42))
                }
            },
            || {
                writes += 1;
                (true, None)
            },
            || Some(true),
        );
        assert_eq!(disposition, ReconcileDisposition::Blocked);
        assert_eq!(writes, 0);

        // Invalid birth (zero sec or microsecond overflow): Blocked, zero writes.
        for bad_birth in [(0, 42), (100, 1_000_000)] {
            let mut writes = 0;
            assert_eq!(
                restore_pid_only_if_needed(
                    bad_birth,
                    || Some(bad_birth),
                    || {
                        writes += 1;
                        (true, None)
                    },
                    || Some(true),
                ),
                ReconcileDisposition::Blocked
            );
            assert_eq!(writes, 0);
        }
    }

    #[test]
    fn publish_settled_undo_retires_wal_on_noop_without_counting_revert() {
        let entry = LedgerEntry {
            effect: AppliedEffect::Nice { pid: 77, prior: 0 },
            applied_at: Instant::now(),
            ttl: DEFAULT_TTL,
            start_sec: 100,
            start_usec: 42,
            justification: "test".to_string(),
            revert_failures: 0,
            decision_id: None,
            previous_owner_high_water: None,
            lineage_conflicted: false,
            reversion_reason: ReversionReason::TtlExpired,
        };

        // NoOp still retires WAL, emits receipt, and leaves outcome.reverted at 0.
        let mut outcome = ReconcileOutcome::default();
        let mut retired = 0;
        publish_settled_undo(&mut outcome, &entry, ReconcileDisposition::NoOp, |_, _| {
            retired += 1;
            Ok(())
        })
        .unwrap();
        assert_eq!(retired, 1);
        assert_eq!(outcome.reverted, 0);
        assert_eq!(outcome.receipts.len(), 1);
        assert_eq!(outcome.receipts[0].disposition, ReconcileDisposition::NoOp);

        // Reverted retires WAL and increments outcome.reverted by 1.
        let mut retired = 0;
        publish_settled_undo(
            &mut outcome,
            &entry,
            ReconcileDisposition::Reverted,
            |_, _| {
                retired += 1;
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(retired, 1);
        assert_eq!(outcome.reverted, 1);
        assert_eq!(outcome.receipts.len(), 2);

        // WAL retirement failure preserves obligation (no receipt, no revert count).
        let mut outcome = ReconcileOutcome::default();
        let err = publish_settled_undo(&mut outcome, &entry, ReconcileDisposition::NoOp, |_, _| {
            Err(std::io::Error::other("disk full"))
        });
        assert!(err.is_err());
        assert_eq!(outcome.reverted, 0);
        assert!(outcome.receipts.is_empty());
    }
}

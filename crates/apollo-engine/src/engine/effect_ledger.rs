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
//!   (start_sec — recycled PIDs keep their fresh state), skips the
//!   current foreground pid, executes the undo, and removes the entry.
//! - `cleanup(live)` drops entries for exited PIDs (kernel already
//!   reclaimed everything — nothing to undo).
//! - Global-handle pattern (mirrors `effect_decay` / `boost_ledger`):
//!   producers sit deep in execute paths where threading a parameter
//!   through the signature chain is disruptive.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::engine::decision_ledger::{
    DecisionId, DecisionLifecycle, ReceiptAttribution, ResolvedDecisionEpisode,
};
use crate::engine::lock_ext::LockRecover;
use crate::engine::mach_qos::{MachQoSManager, SchedulingTier};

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
    /// captured prior band verbatim. `prior < 0` = unreadable at apply
    /// time → undo skips the jetsam write (guessing a band would fight
    /// runningboard) and relies on the kernel's own lifecycle moves.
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
        AppliedEffect::JetsamPriority { .. } | AppliedEffect::Memlimit { .. } => {
            family == "memorystatus"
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
    /// PID-identity guard: live start_sec must match at undo time.
    start_sec: u64,
    /// Why the effect was applied — for the revert log line.
    justification: String,
    /// Number of consecutive undo failures for this applied effect. Retries
    /// remain enabled, but repeated attempts are not reported as new failures.
    revert_failures: u8,
    /// Decision that most recently established/refreshed this reversible
    /// effect. It lives with the effect so bounded DecisionLedger history cannot
    /// erase apply -> rollback lineage before the effect's TTL is reconciled.
    decision_id: Option<DecisionId>,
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
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct PersistedLedgerEntry {
    effect: AppliedEffect,
    remaining_ttl_millis: u64,
    start_sec: u64,
    justification: String,
    revert_failures: u8,
    #[serde(default)]
    decision_id: Option<DecisionId>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EffectLedgerRestoreStats {
    pub restored: u64,
    pub rejected: u64,
    pub capacity_lost: u64,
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
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReconcileReceipt {
    pub effect: AppliedEffect,
    pub disposition: ReconcileDisposition,
    pub parent_decision_id: Option<DecisionId>,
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
        start_sec: u64,
        justification: &'static str,
    ) {
        self.entries.insert(
            (effect.pid(), effect.kind()),
            LedgerEntry {
                effect,
                applied_at: Instant::now(),
                ttl,
                start_sec,
                justification: justification.to_string(),
                revert_failures: 0,
                decision_id: None,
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
        }) {
            entry.decision_id = Some(decision_id);
            bound += 1;
        }
        bound
    }

    fn bind_resolved_decision_lineage(&mut self, episodes: &[ResolvedDecisionEpisode]) -> usize {
        let mut bound = 0;
        for episode in episodes {
            if episode.envelope.lifecycle != DecisionLifecycle::Applied
                || !episode
                    .envelope
                    .receipt
                    .as_ref()
                    .and_then(|receipt| receipt.attribution.as_ref())
                    .is_some_and(ReceiptAttribution::grants_local_authority)
            {
                continue;
            }
            bound += self.bind_decision_lineage(
                &episode.envelope.action_key,
                &episode.envelope.target,
                episode.id,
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

    fn contains(&self, effect: &AppliedEffect) -> bool {
        self.entries.contains_key(&(effect.pid(), effect.kind()))
    }

    fn contains_identity(&self, effect: &AppliedEffect, start_sec: u64) -> bool {
        self.entries
            .get(&(effect.pid(), effect.kind()))
            .is_some_and(|entry| start_sec != 0 && entry.start_sec == start_sec)
    }

    fn is_owned_by(&self, effect: &AppliedEffect, justification: &'static str) -> bool {
        self.entries
            .get(&(effect.pid(), effect.kind()))
            .is_some_and(|entry| entry.justification == justification)
    }

    fn refresh_if_justification(
        &mut self,
        effect: &AppliedEffect,
        ttl: Duration,
        start_sec: u64,
        justification: &'static str,
    ) -> bool {
        let Some(entry) = self.entries.get_mut(&(effect.pid(), effect.kind())) else {
            return false;
        };
        if entry.justification != justification || entry.start_sec != start_sec {
            return false;
        }
        entry.applied_at = Instant::now();
        entry.ttl = ttl;
        true
    }

    /// Entries past TTL, excluding the foreground pid. Returned entries
    /// are removed — the caller MUST execute the undo (or the effect is
    /// orphaned again). Use [`reconcile_global`] for the full loop.
    fn drain_expired(&mut self, foreground_pid: Option<u32>) -> Vec<LedgerEntry> {
        let now = Instant::now();
        let expired: Vec<(u32, u8)> = self
            .entries
            .iter()
            .filter(|((pid, _), e)| {
                Some(*pid) != foreground_pid && now.duration_since(e.applied_at) >= e.ttl
            })
            .map(|(k, _)| *k)
            .collect();
        expired
            .into_iter()
            .filter_map(|k| self.entries.remove(&k))
            .collect()
    }

    /// Drop entries for PIDs that exited.
    pub fn cleanup(&mut self, live_pids: &[u32]) {
        let live: std::collections::HashSet<u32> = live_pids.iter().copied().collect();
        self.entries.retain(|(pid, _), _| live.contains(pid));
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn persisted(&self) -> EffectLedgerPersisted {
        let now = Instant::now();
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
                    justification: entry
                        .justification
                        .chars()
                        .take(MAX_JUSTIFICATION_CHARS)
                        .collect(),
                    revert_failures: entry.revert_failures,
                    decision_id: entry.decision_id,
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
        }
    }

    pub fn restore(persisted: EffectLedgerPersisted) -> (Self, EffectLedgerRestoreStats) {
        let mut ledger = Self::new();
        let mut stats = EffectLedgerRestoreStats {
            capacity_lost: persisted.capacity_lost_total,
            ..EffectLedgerRestoreStats::default()
        };
        if persisted.entries.len() > MAX_EFFECT_LEDGER_ENTRIES {
            stats.rejected = persisted.entries.len() as u64;
            return (ledger, stats);
        }
        let now = Instant::now();
        for entry in persisted.entries {
            if entry.effect.pid() == 0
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
                    ttl: Duration::from_millis(entry.remaining_ttl_millis),
                    start_sec: entry.start_sec,
                    justification: entry.justification,
                    revert_failures: entry.revert_failures,
                    decision_id: entry.decision_id.filter(|id| id.0 > 0),
                },
            );
            stats.restored = stats.restored.saturating_add(1);
        }
        (ledger, stats)
    }

    fn refresh_nice(&mut self, pid: u32, ttl: Duration) -> bool {
        let Some(entry) = self.entries.get_mut(&(pid, 0)) else {
            return false;
        };
        entry.applied_at = Instant::now();
        entry.ttl = ttl;
        true
    }
}

impl Default for EffectLedger {
    fn default() -> Self {
        Self::new()
    }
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
    start_sec: u64,
    justification: &'static str,
) {
    with_global(|l| l.record(effect, ttl, start_sec, justification));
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
pub fn refresh_nice_global(pid: u32, ttl: Duration) -> bool {
    with_global(|ledger| ledger.refresh_nice(pid, ttl))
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

pub fn is_global_owner(effect: &AppliedEffect, justification: &'static str) -> bool {
    with_global(|ledger| ledger.is_owned_by(effect, justification))
}

/// Returns true when any Apollo producer currently owns this effect kind for
/// the PID. Lease-style producers use this before mutation so they do not
/// replace another producer's rollback backstop.
pub fn is_global_tracked(effect: &AppliedEffect) -> bool {
    with_global(|ledger| ledger.contains(effect))
}

pub fn is_global_tracked_identity(effect: &AppliedEffect, start_sec: u64) -> bool {
    with_global(|ledger| ledger.contains_identity(effect, start_sec))
}

pub fn refresh_global_if_justification(
    effect: &AppliedEffect,
    ttl: Duration,
    start_sec: u64,
    justification: &'static str,
) -> bool {
    with_global(|ledger| ledger.refresh_if_justification(effect, ttl, start_sec, justification))
}

/// Observability: current ledger size.
pub fn len_global() -> usize {
    with_global(|l| l.len())
}

pub fn snapshot_global() -> EffectLedgerPersisted {
    with_global(|ledger| ledger.persisted())
}

pub fn restore_global(persisted: EffectLedgerPersisted) -> EffectLedgerRestoreStats {
    let (restored, stats) = EffectLedger::restore(persisted);
    with_global(|ledger| *ledger = restored);
    stats
}

/// Drop entries for exited PIDs.
pub fn cleanup_global(live_pids: &[u32]) {
    with_global(|l| l.cleanup(live_pids));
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
    let expired = with_global(|l| l.drain_expired(foreground_pid));
    if expired.is_empty() {
        return ReconcileOutcome::default();
    }
    const PRIO_DARWIN_BG: libc::c_int = 0x1000;
    let mut outcome = ReconcileOutcome::default();
    let mut retry = Vec::new();
    for mut entry in expired {
        let pid = entry.effect.pid();
        // PID-identity guard: only undo on the same process we mutated.
        let (live_sec, _) = crate::engine::daemon_helpers::pid_start_time(pid);
        if live_sec == 0 || live_sec != entry.start_sec {
            outcome.push_receipt(ReconcileReceipt {
                effect: entry.effect,
                disposition: ReconcileDisposition::NoOp,
                parent_decision_id: entry.decision_id,
            });
            continue;
        }
        let reverted = match entry.effect {
            AppliedEffect::Nice { pid, prior } => {
                (unsafe { libc::setpriority(libc::PRIO_PROCESS, pid, prior) }) == 0
            }
            AppliedEffect::MachTier { pid } => {
                let mut qos = qos_mgr.lock_recover();
                let result = qos.set_tier(pid, SchedulingTier::Normal);
                result.mutated || qos.current_tier(pid) == Some(SchedulingTier::Normal)
            }
            AppliedEffect::TaskQoS { pid } => {
                let mut qos = qos_mgr.lock_recover();
                qos.set_latency_and_throughput(
                    pid,
                    crate::engine::mach_qos::LatencyTier::Default,
                    crate::engine::mach_qos::ThroughputTier::Default,
                )
                .mutated
            }
            AppliedEffect::JetsamPriority { pid, prior } => {
                if prior >= 0 {
                    crate::engine::jetsam_control::set_priority(pid, prior).is_ok()
                } else {
                    true
                }
            }
            AppliedEffect::AppNap { pid } => {
                let mut qos = qos_mgr.lock_recover();
                qos.set_app_nap(pid, false)
            }
            AppliedEffect::Memlimit { pid } => {
                crate::engine::jetsam_control::set_memlimit(pid, 0, 0).is_ok()
            }
            AppliedEffect::DarwinBg { pid } => {
                (unsafe { libc::setpriority(PRIO_DARWIN_BG, pid, 0) }) == 0
            }
        };
        if !reverted {
            outcome.push_receipt(ReconcileReceipt {
                effect: entry.effect,
                disposition: ReconcileDisposition::Failed,
                parent_decision_id: entry.decision_id,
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
        crate::engine::lse_counters::LSE_COUNTERS.inc_effect_ledger_revert();
        outcome.push_receipt(ReconcileReceipt {
            effect: entry.effect,
            disposition: ReconcileDisposition::Reverted,
            parent_decision_id: entry.decision_id,
        });
        tracing::debug!(
            pid,
            effect = ?entry.effect,
            justification = entry.justification,
            "effect-ledger: reverted expired effect"
        );
        outcome.reverted += 1;
    }
    if !retry.is_empty() {
        with_global(|ledger| {
            for entry in retry {
                ledger
                    .entries
                    .insert((entry.effect.pid(), entry.effect.kind()), entry);
            }
        });
    }
    outcome
}

/// Evolve iter-5 (2026-06-10): does this process carry Apollo's boost
/// signature (nice exactly -10) and is it safe to revert at startup?
/// Apollo is the only thing that sets nice=-10 (the boost path); the
/// kernel uses -20 for kernel_task and other values for its own daemons.
/// Hard-protected names are never touched. Used by the daemon's
/// startup orphan-adoption sweep to clean cross-restart ratchets the
/// in-memory ledger can't see.
pub fn is_orphan_boost_signature(nice: i32, hard_protected: bool) -> bool {
    nice == -10 && !hard_protected
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nice(pid: u32) -> AppliedEffect {
        AppliedEffect::Nice { pid, prior: 0 }
    }

    #[test]
    fn orphan_boost_signature_only_matches_minus_ten_unprotected() {
        assert!(is_orphan_boost_signature(-10, false), "Apollo signature");
        assert!(
            !is_orphan_boost_signature(-10, true),
            "hard-protected exempt"
        );
        assert!(
            !is_orphan_boost_signature(-20, false),
            "kernel_task -20 not ours"
        );
        assert!(!is_orphan_boost_signature(0, false), "default nice");
        assert!(
            !is_orphan_boost_signature(-5, false),
            "other negative not ours"
        );
    }

    #[test]
    fn reconcile_receipt_preserves_effect_family_and_pid() {
        let receipt = ReconcileReceipt {
            effect: AppliedEffect::Memlimit { pid: 42 },
            disposition: ReconcileDisposition::Reverted,
            parent_decision_id: Some(DecisionId(7)),
        };

        assert_eq!(receipt.action_key(), "memorystatus:effect_reconcile");
        assert_eq!(receipt.target(), "pid:42");
        assert_eq!(receipt.parent_decision_id, Some(DecisionId(7)));
    }

    #[test]
    fn reversible_effect_keeps_decision_lineage_across_checkpoint() {
        let mut ledger = EffectLedger::new();
        ledger.record(
            nice(901_011),
            Duration::from_secs(60),
            42,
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
    fn boost_binds_every_effect_it_created_without_stealing_other_owners() {
        let pid = 901_012;
        let mut ledger = EffectLedger::new();
        ledger.record(
            AppliedEffect::Nice { pid, prior: 0 },
            Duration::from_secs(60),
            42,
            "boost: renice -10",
        );
        ledger.record(
            AppliedEffect::MachTier { pid },
            Duration::from_secs(60),
            42,
            "boost: Foreground tier",
        );
        ledger.record(
            AppliedEffect::TaskQoS { pid },
            Duration::from_secs(60),
            42,
            "boost: interactive task QoS",
        );
        ledger.record(
            AppliedEffect::AppNap { pid },
            Duration::from_secs(60),
            42,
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
        let pid = 901_013;
        let mut effects = EffectLedger::new();
        effects.record(
            AppliedEffect::MachTier { pid },
            Duration::from_secs(60),
            42,
            "thermal: E-core migration",
        );
        effects.record(
            AppliedEffect::TaskQoS { pid },
            Duration::from_secs(60),
            42,
            "another-owner",
        );

        let mut cycle = crate::engine::decision_ledger::CycleDecisionEvents::default();
        cycle.push(
            crate::engine::decision_ledger::ActuatorDecisionEvent::local(
                "thermal_interrupt:mach_tier_background",
                format!("Worker:pid:{pid}"),
                7,
                crate::engine::decision_ledger::ActuatorDecisionOutcome::Applied,
                "resource-interrupt",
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
    fn record_refreshes_ttl_on_reapply() {
        let mut l = EffectLedger::new();
        l.record(nice(901_001), Duration::from_secs(1), 42, "test");
        // Backdate, then re-record — the refresh must reset the clock.
        if let Some(e) = l.entries.get_mut(&(901_001, 0)) {
            e.applied_at = Instant::now() - Duration::from_secs(5);
        }
        l.record(nice(901_001), Duration::from_secs(60), 42, "test");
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
            justification: "test".to_string(),
            revert_failures: 0,
            decision_id: None,
        };

        assert!(schedule_revert_retry(&mut entry));
        assert_eq!(entry.ttl, REVERT_RETRY_TTL);
        assert!(!schedule_revert_retry(&mut entry));
        assert_eq!(entry.ttl, REVERT_RETRY_TTL);
        assert!(!schedule_revert_retry(&mut entry));
        assert_eq!(entry.ttl, REVERT_SLOW_RETRY_TTL);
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
            42,
            "test",
        );

        assert!(ledger.refresh_nice(901_007, Duration::from_secs(60)));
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
                1_000 + index as u64,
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
        ledger.record(effect, Duration::from_secs(1), 77, "expired-owner");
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
    fn drain_respects_ttl_and_foreground() {
        let mut l = EffectLedger::new();
        l.record(nice(901_002), Duration::from_secs(0), 7, "test");
        // Foreground exclusion holds even when expired.
        assert!(l.drain_expired(Some(901_002)).is_empty());
        // Non-foreground expired entry drains exactly once.
        let d = l.drain_expired(None);
        assert_eq!(d.len(), 1);
        assert_eq!(d[0].start_sec, 7);
        assert!(l.drain_expired(None).is_empty());
    }

    #[test]
    fn upsert_key_is_pid_plus_kind() {
        let mut l = EffectLedger::new();
        l.record(nice(901_003), DEFAULT_TTL, 1, "a");
        l.record(
            AppliedEffect::MachTier { pid: 901_003 },
            DEFAULT_TTL,
            1,
            "b",
        );
        l.record(AppliedEffect::TaskQoS { pid: 901_003 }, DEFAULT_TTL, 1, "c");
        assert_eq!(l.len(), 3, "different kinds for same pid coexist");
        l.record(nice(901_003), DEFAULT_TTL, 1, "a2");
        assert_eq!(l.len(), 3, "same (pid, kind) upserts");
    }

    #[test]
    fn cleanup_drops_dead_pids() {
        let mut l = EffectLedger::new();
        l.record(nice(901_004), DEFAULT_TTL, 1, "t");
        l.record(nice(901_005), DEFAULT_TTL, 1, "t");
        l.cleanup(&[901_005]);
        assert_eq!(l.len(), 1);
    }

    #[test]
    fn forget_removes_without_undo() {
        let mut l = EffectLedger::new();
        let e = nice(901_006);
        l.record(e, DEFAULT_TTL, 1, "t");
        l.forget(&e);
        assert!(l.is_empty());
    }

    #[test]
    fn conditional_forget_preserves_newer_owner() {
        let mut ledger = EffectLedger::new();
        let effect = AppliedEffect::MachTier { pid: 901_008 };
        ledger.record(effect, DEFAULT_TTL, 1, "new-owner");

        assert!(!ledger.forget_if_justification(&effect, "old-owner"));
        assert!(!ledger.is_owned_by(&effect, "old-owner"));
        assert_eq!(ledger.len(), 1);
        assert!(ledger.is_owned_by(&effect, "new-owner"));
        assert!(!ledger.refresh_if_justification(&effect, Duration::from_secs(1), 1, "old-owner"));
        assert!(!ledger.refresh_if_justification(&effect, Duration::from_secs(1), 2, "new-owner"));
        assert!(ledger.refresh_if_justification(&effect, Duration::from_secs(1), 1, "new-owner"));
        assert!(ledger.forget_if_justification(&effect, "new-owner"));
        assert!(ledger.is_empty());
    }

    #[test]
    fn contains_detects_effect_kind_conflicts() {
        let mut ledger = EffectLedger::new();
        let tier = AppliedEffect::MachTier { pid: 901_010 };
        let task = AppliedEffect::TaskQoS { pid: 901_010 };
        ledger.record(tier, DEFAULT_TTL, 1, "tier-owner");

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
            55,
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
        l.record(e, DEFAULT_TTL, 55, "memory-budget: jetsam inactive limit");
        assert_eq!(l.len(), 1);
        l.forget(&e);
        assert!(l.is_empty(), "forget drops the entry without a second undo");

        // Memlimit coexists with other kinds for the same pid (upsert key).
        l.record(e, DEFAULT_TTL, 55, "m");
        l.record(nice(901_007), DEFAULT_TTL, 55, "n");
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
            77,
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
        l.record(nap, DEFAULT_TTL, 77, "x");
        l.forget(&nap);
        assert!(
            l.is_empty(),
            "forget drops app-nap without a second release"
        );

        // App-Nap and a thermal MachTier demotion of the SAME pid are
        // distinct ledger keys (different effect kinds) — both must survive.
        l.record(nap, DEFAULT_TTL, 77, "nap");
        l.record(tier, DEFAULT_TTL, 77, "thermal: E-core migration");
        l.record(bg, DEFAULT_TTL, 88, "thermal: E-core migration");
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
}

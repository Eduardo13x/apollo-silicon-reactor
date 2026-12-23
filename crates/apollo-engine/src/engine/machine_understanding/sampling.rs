//! Bounded *read-only* process observation schedule. This only chooses from an
//! ALREADY refreshed and sorted sysinfo census. It never probes a PID, reads
//! memory, issues a permit, or makes a causal/task/host-independence claim.
//!
//! Fix the longitudinal sampling window before future RSS observations and
//! reserve at least one slot for fair round-robin coverage. No favorable
//! outcome can extend an anchor, replace a missing label, or fill a gap.

use super::types::{EntityId, WorkloadClass};
use serde::{Deserialize, Serialize};

const PROCESS_FACT_TTL_NS: u64 = 5_000_000_000;
pub const PROCESS_ANCHOR_WINDOW: u8 = 64;

/// Aggregate read-only scheduler coverage. No PID, application identity,
/// process memory value or task outcome is serialized in these counters.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProcessSamplingStats {
    pub refreshed_censuses: u64,
    /// The existing sysinfo census was updated, but Continuity/overhead denied
    /// optional native PID probes. This is neither a failed sensor nor a
    /// verified missing process; count it independently of process_expected.
    #[serde(default)]
    pub optional_denied_censuses: u64,
    /// Bounded native probe opportunities selected from a previously
    /// refreshed inventory. No new system-wide census was performed.
    #[serde(default)]
    pub cached_native_windows: u64,
    /// XNU identity, RSS or physical acquisition-clock check failed; never
    /// count it as an accepted Direct observation.
    #[serde(default)]
    pub native_read_failed: u64,
    /// Aggregate native identity probes, never the identity of a process.
    /// Old snapshots remain readable, but new telemetry does not contain
    /// identity-bearing field names that violate the privacy contract.
    #[serde(default, alias = "pid_probes_selected")]
    pub identity_probes_selected: u64,
    #[serde(default)]
    pub kernel_birth_verified: u64,
    #[serde(default)]
    pub native_rss_verified: u64,
    #[serde(default)]
    pub direct_rss_ingested: u64,
    #[serde(default)]
    pub direct_rss_rejected: u64,
    pub fair_process_slots: u64,
    pub anchor_windows_started: u64,
    pub anchor_scheduled: u64,
    pub anchor_verified: u64,
    pub anchor_missed: u64,
    pub anchor_retired: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProcessSamplingScope {
    pub source_generation: u64,
    pub workload_id: u64,
    pub context_revision: u64,
    pub workload: WorkloadClass,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Anchor {
    pid: u32,
    entity: EntityId,
    last_verified_ns: u64,
    remaining_opportunities: u8,
}

#[derive(Debug, Default, Clone)]
pub struct BoundedProcessSampler {
    anchor: Option<Anchor>,
    scope: Option<ProcessSamplingScope>,
    selection_ns: u64,
    selected_pids: Vec<u32>,
    excluded_pid: Option<u32>,
    pending_anchor_ns: Option<u64>,
    stats: ProcessSamplingStats,
}

impl BoundedProcessSampler {
    pub fn stats(&self) -> ProcessSamplingStats {
        self.stats
    }

    pub fn record_optional_denied_census(&mut self) {
        self.stats.optional_denied_censuses = self.stats.optional_denied_censuses.saturating_add(1);
    }

    pub fn record_native_read_failure(&mut self) {
        self.stats.native_read_failed = self.stats.native_read_failed.saturating_add(1);
    }

    pub fn record_pid_probe(&mut self) {
        self.stats.identity_probes_selected = self.stats.identity_probes_selected.saturating_add(1);
    }

    pub fn record_kernel_birth(&mut self) {
        self.stats.kernel_birth_verified = self.stats.kernel_birth_verified.saturating_add(1);
    }

    pub fn record_native_rss(&mut self) {
        self.stats.native_rss_verified = self.stats.native_rss_verified.saturating_add(1);
    }

    pub fn record_direct_rss(&mut self, accepted: bool) {
        if accepted {
            self.stats.direct_rss_ingested = self.stats.direct_rss_ingested.saturating_add(1);
        } else {
            self.stats.direct_rss_rejected = self.stats.direct_rss_rejected.saturating_add(1);
        }
    }

    fn account_missing_anchor(&mut self) {
        if self.pending_anchor_ns.take().is_some() {
            self.stats.anchor_missed = self.stats.anchor_missed.saturating_add(1);
        }
    }

    fn retire_anchor(&mut self) {
        if self.anchor.take().is_some() {
            self.stats.anchor_retired = self.stats.anchor_retired.saturating_add(1);
        }
    }

    /// Retire all ephemeral continuity on opt-out, source/owner renewal or an
    /// explicit contextual safety boundary. This has no persistent identity.
    pub fn reset_scope(&mut self) {
        self.account_missing_anchor();
        self.retire_anchor();
        self.selected_pids.clear();
        self.excluded_pid = None;
        self.selection_ns = 0;
        self.scope = None;
    }

    /// Choose indices within a sorted process list. The owner calls this only
    /// on a genuinely refreshed census and never outside the existing 8/2
    /// bounded process sampling budget. No process fields except PID are read.
    ///
    /// Return the next round-robin offset. When an anchor consumes a slot,
    /// every other slot keeps traversing the census, including skipped anchor.
    pub fn choose<F>(
        &mut self,
        count: usize,
        offset: usize,
        budget: usize,
        at_ns: u64,
        scope: ProcessSamplingScope,
        pid_at: F,
    ) -> (Vec<usize>, usize)
    where
        F: Fn(usize) -> u32,
    {
        self.choose_from_inventory(count, offset, budget, at_ns, scope, true, None, pid_at)
    }

    /// A cached sysinfo inventory is ONLY a candidate selector; it makes no
    /// fresh census claim, infers no exits and supplies no Direct label. The
    /// daemon must independently verify PID+birth and read native RSS for
    /// every selected candidate before admitting a Source1 fact.
    pub fn choose_cached<F>(
        &mut self,
        count: usize,
        offset: usize,
        budget: usize,
        at_ns: u64,
        scope: ProcessSamplingScope,
        pid_at: F,
    ) -> (Vec<usize>, usize)
    where
        F: Fn(usize) -> u32,
    {
        self.choose_from_inventory(count, offset, budget, at_ns, scope, false, None, pid_at)
    }

    /// A prospectively reserved Joint PID already owns its separate XNU RSS
    /// slot. Continue the normal 2s independent Source1 fair opportunity
    /// without probing that same PID twice or borrowing its reserved label.
    /// The cached inventory supplies only candidate PIDs, never Direct RSS.
    #[allow(clippy::too_many_arguments)]
    pub fn choose_cached_excluding_pid<F>(
        &mut self,
        count: usize,
        offset: usize,
        budget: usize,
        at_ns: u64,
        scope: ProcessSamplingScope,
        reserved_pid: u32,
        pid_at: F,
    ) -> (Vec<usize>, usize)
    where
        F: Fn(usize) -> u32,
    {
        self.choose_from_inventory(
            count,
            offset,
            budget,
            at_ns,
            scope,
            false,
            Some(reserved_pid),
            pid_at,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn choose_from_inventory<F>(
        &mut self,
        count: usize,
        offset: usize,
        budget: usize,
        at_ns: u64,
        scope: ProcessSamplingScope,
        is_fresh_census: bool,
        reserved_pid: Option<u32>,
        pid_at: F,
    ) -> (Vec<usize>, usize)
    where
        F: Fn(usize) -> u32,
    {
        self.selected_pids.clear();
        self.excluded_pid = None;
        self.selection_ns = 0;
        if at_ns == 0 || count == 0 || budget == 0 || scope.source_generation == 0 {
            self.account_missing_anchor();
            self.retire_anchor();
            return (Vec::new(), offset);
        }
        self.account_missing_anchor();
        if is_fresh_census {
            self.stats.refreshed_censuses = self.stats.refreshed_censuses.saturating_add(1);
        } else {
            self.stats.cached_native_windows = self.stats.cached_native_windows.saturating_add(1);
        }
        if self.scope != Some(scope) {
            self.retire_anchor();
        }
        self.scope = Some(scope);
        self.selection_ns = at_ns;

        // Fixed windows cannot be prolonged by successful observations. A
        // missing/recycled PID or a timestamp gap invalidates continuity.
        if let Some(previous) = self.anchor {
            if previous.remaining_opportunities == 0
                || at_ns <= previous.last_verified_ns
                || at_ns - previous.last_verified_ns > PROCESS_FACT_TTL_NS
            {
                self.excluded_pid = Some(previous.pid);
                self.retire_anchor();
            }
        }
        let max = budget.min(count);
        let mut anchored_index = None;
        if max >= 2 {
            if let Some(anchor) = self.anchor {
                // Sorted input permits O(log n) anchor lookup without an
                // additional OS process enumeration or per-PID probe.
                let mut lo = 0;
                let mut hi = count;
                while lo < hi {
                    let middle = lo + (hi - lo) / 2;
                    if pid_at(middle) < anchor.pid {
                        lo = middle + 1;
                    } else {
                        hi = middle;
                    }
                }
                if lo < count && pid_at(lo) == anchor.pid && reserved_pid != Some(anchor.pid) {
                    anchored_index = Some(lo);
                } else {
                    self.excluded_pid = Some(anchor.pid);
                    self.retire_anchor();
                }
            }
        }
        let mut indices = Vec::with_capacity(max);
        if let Some(index) = anchored_index {
            indices.push(index);
            self.pending_anchor_ns = Some(at_ns);
            self.stats.anchor_scheduled = self.stats.anchor_scheduled.saturating_add(1);
            if let Some(anchor) = self.anchor.as_mut() {
                // Consume an opportunity on SCHEDULE, not on good outcome.
                anchor.remaining_opportunities -= 1;
            }
        }
        let mut inspected = 0;
        let normalized = offset % count;
        while indices.len() < max && inspected < count {
            let index = (normalized + inspected) % count;
            inspected += 1;
            if Some(index) != anchored_index && reserved_pid != Some(pid_at(index)) {
                indices.push(index);
            }
        }
        self.stats.fair_process_slots = self
            .stats
            .fair_process_slots
            .saturating_add((indices.len() - usize::from(anchored_index.is_some())) as u64);
        self.selected_pids
            .extend(indices.iter().map(|&index| pid_at(index)));
        (indices, (normalized + inspected) % count)
    }

    /// Called only after the daemon validates a kernel PID+birth. A process
    /// with the same numerical PID and another birth is NOT the same anchor.
    /// This does not inspect RSS and cannot cherry-pick a favorable label.
    pub fn verified_identity(&mut self, pid: u32, entity: EntityId, at_ns: u64) {
        if at_ns != self.selection_ns || !self.selected_pids.contains(&pid) {
            return;
        }
        if let Some(anchor) = self.anchor {
            if anchor.pid == pid {
                if anchor.entity == entity {
                    if let Some(current) = self.anchor.as_mut() {
                        current.last_verified_ns = at_ns;
                    }
                    if self.pending_anchor_ns.take() == Some(at_ns) {
                        self.stats.anchor_verified = self.stats.anchor_verified.saturating_add(1);
                    }
                } else {
                    self.account_missing_anchor();
                    self.retire_anchor();
                    self.excluded_pid = Some(pid);
                }
                return;
            }
            // A reserved window cannot be replaced early merely because a
            // second process has more useful/favorable future measurements.
            return;
        }
        if self.excluded_pid == Some(pid) {
            return;
        }
        self.anchor = Some(Anchor {
            pid,
            entity,
            last_verified_ns: at_ns,
            // The first verified sample consumed opportunity #1.
            remaining_opportunities: PROCESS_ANCHOR_WINDOW - 1,
        });
        self.stats.anchor_windows_started = self.stats.anchor_windows_started.saturating_add(1);
    }

    pub fn anchored(&self) -> bool {
        self.anchor.is_some()
    }

    /// Resolve only the existing pinned process, never search for a substitute.
    pub fn anchored_pid(&self, entity: EntityId) -> Option<u32> {
        self.anchor
            .filter(|anchor| anchor.entity == entity)
            .map(|anchor| anchor.pid)
    }

    /// A direct read of the same pinned birth renews freshness, not the
    /// census opportunity budget or the identity of the anchor.
    pub fn refresh_anchor(&mut self, entity: EntityId, now_ns: u64) {
        if let Some(anchor) = self
            .anchor
            .as_mut()
            .filter(|anchor| anchor.entity == entity)
        {
            anchor.last_verified_ns = anchor.last_verified_ns.max(now_ns);
        }
    }

    /// No caller-provided PID or RSS: only the kernel-verified preselected
    /// process identity for THIS refreshed sampling opportunity may pair with
    /// the separately permitted host Direct pressure observation.
    pub fn verified_anchor_at(&self, observed_ns: u64) -> Option<EntityId> {
        self.anchor
            .filter(|anchor| {
                observed_ns > 0
                    && observed_ns == self.selection_ns
                    && anchor.last_verified_ns == observed_ns
                    && self.selected_pids.contains(&anchor.pid)
            })
            .map(|anchor| anchor.entity)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scope(generation: u64, workload_id: u64, revision: u64) -> ProcessSamplingScope {
        ProcessSamplingScope {
            source_generation: generation,
            workload_id,
            context_revision: revision,
            workload: WorkloadClass::Compiling,
        }
    }

    #[test]
    fn r87_one_anchor_and_at_least_one_fair_slot_even_at_display_budget_two() {
        let pids: Vec<u32> = (1..=1_024).collect();
        let mut sampler = BoundedProcessSampler::default();
        let now = 9_000_000_000;
        let (first, mut offset) =
            sampler.choose(pids.len(), 71, 8, now, scope(1, 17, 2), |i| pids[i]);
        assert_eq!(first.len(), 8);
        sampler.verified_identity(pids[first[0]], EntityId(11), now);
        assert!(sampler.anchored());
        let mut fair = Vec::new();
        for step in 1..=64 {
            let at = now + step * 2_400_000_000;
            let (selected, next) =
                sampler.choose(pids.len(), offset, 2, at, scope(1, 17, 2), |i| pids[i]);
            assert_eq!(selected.len(), 2);
            assert_ne!(selected[0], selected[1]);
            if step <= 63 {
                assert_eq!(pids[selected[0]], pids[first[0]]);
                sampler.verified_identity(pids[selected[0]], EntityId(11), at);
            }
            fair.push(pids[selected[1]]);
            offset = next;
        }
        fair.sort_unstable();
        fair.dedup();
        assert_eq!(
            fair.len(),
            64,
            "census continues despite fixed longitudinal reservation"
        );
        assert_ne!(
            pids[first[0]], fair[0],
            "the anchor is not a substitute for fair census"
        );
        let stats = sampler.stats();
        assert_eq!(stats.refreshed_censuses, 65);
        assert_eq!(stats.anchor_windows_started, 1);
        assert_eq!(stats.anchor_scheduled, 63);
        assert_eq!(stats.anchor_verified, 63);
        assert_eq!(stats.anchor_missed, 0);
        assert!(stats.fair_process_slots >= 72);
    }

    #[test]
    fn cached_inventory_opportunities_preserve_census_truth_and_bounded_anchors() {
        let mut sampler = BoundedProcessSampler::default();
        let pids = [11, 12, 13, 14, 15];
        let scope = scope(1, 11, 2);
        let at = 10_000_000_000;
        let (chosen, offset) = sampler.choose(pids.len(), 0, 2, at, scope, |i| pids[i]);
        assert_eq!(chosen.len(), 2);
        sampler.verified_identity(pids[0], EntityId(123), at);
        assert!(sampler.anchored());
        for step in 1..=3 {
            let stamp = at + step * 2_000_000_000;
            let (selected, _) =
                sampler.choose_cached(pids.len(), offset, 2, stamp, scope, |i| pids[i]);
            assert!(selected.len() <= 2);
            assert_eq!(pids[selected[0]], pids[0]);
            sampler.verified_identity(pids[0], EntityId(123), stamp);
        }
        let stats = sampler.stats();
        assert_eq!(stats.refreshed_censuses, 1);
        assert_eq!(stats.cached_native_windows, 3);
        assert_eq!(stats.anchor_verified, 3);
        sampler.record_native_read_failure();
        sampler.record_direct_rss(false);
        assert_eq!(sampler.stats().native_read_failed, 1);
        assert_eq!(sampler.stats().direct_rss_ingested, 0);
        assert_eq!(sampler.stats().direct_rss_rejected, 1);
    }

    #[test]
    fn late_physical_rss_receipt_renews_anchor_freshness_only_after_valid_ingress() {
        let pids = [11, 12, 13, 14];
        let s = scope(1, 11, 2);
        let start = 1_000_000_000;
        let physical = start + 1_500_000_000;
        let next = start + 6_000_000_000;
        let mut accepted = BoundedProcessSampler::default();
        let (chosen, _) = accepted.choose(4, 0, 2, start, s, |i| pids[i]);
        assert_eq!(chosen, [0, 1]);
        accepted.verified_identity(11, EntityId(123), start);
        assert_eq!(accepted.verified_anchor_at(start), Some(EntityId(123)));
        // A real, exact PID+birth RSS Direct admitted 1.5 seconds after the
        // owner tick cannot be timestamped backward to that tick.
        accepted.record_direct_rss(true);
        accepted.refresh_anchor(EntityId(123), physical);
        let (future, _) = accepted.choose_cached(4, 1, 2, next, s, |i| pids[i]);
        assert_eq!(
            pids[future[0]], 11,
            "4.5s since accepted native RSS is live"
        );
        assert_eq!(accepted.stats().anchor_windows_started, 1);
        assert_eq!(accepted.stats().cached_native_windows, 1);

        // The same syscall attempted but rejected by producer admission
        // cannot extend a Source1 anchor or preserve a Joint cohort.
        let mut rejected = BoundedProcessSampler::default();
        rejected.choose(4, 0, 2, start, s, |i| pids[i]);
        rejected.verified_identity(11, EntityId(123), start);
        rejected.record_direct_rss(false);
        let (expired, _) = rejected.choose_cached(4, 1, 2, next, s, |i| pids[i]);
        assert_ne!(pids[expired[0]], 11);
        assert!(!rejected.anchored());
        assert_eq!(rejected.stats().direct_rss_rejected, 1);
    }

    #[test]
    fn r88_fixed_anchor_window_does_not_extend_for_favorable_outcomes_and_rotates() {
        let pids: Vec<u32> = (10..=100).collect();
        let mut sampler = BoundedProcessSampler::default();
        let (first, mut offset) =
            sampler.choose(91, 2, 8, 1_000_000_000, scope(1, 7, 1), |i| pids[i]);
        let original = pids[first[0]];
        sampler.verified_identity(original, EntityId(49), 1_000_000_000);
        for step in 1..=63 {
            let now = 1_000_000_000 + step * 2_400_000_000;
            let (indices, next) = sampler.choose(91, offset, 8, now, scope(1, 7, 1), |i| pids[i]);
            assert_eq!(pids[indices[0]], original);
            sampler.verified_identity(original, EntityId(49), now);
            offset = next;
        }
        let now = 1_000_000_000 + 64 * 2_400_000_000;
        let (indices, _) = sampler.choose(91, offset, 8, now, scope(1, 7, 1), |i| pids[i]);
        assert_ne!(
            pids[indices[0]], original,
            "finished window cannot renew same PID on its results"
        );
        sampler.verified_identity(pids[indices[0]], EntityId(50), now);
        assert!(sampler.anchored());
    }

    #[test]
    fn r89_birth_scope_missing_optional_and_expired_receipt_fail_closed() {
        let pids = [10, 20, 30, 40];
        let mut s = BoundedProcessSampler::default();
        let (indices, _) = s.choose(4, 0, 2, 100, scope(1, 7, 1), |i| pids[i]);
        assert_eq!(indices, vec![0, 1]);
        s.verified_identity(10, EntityId(100), 100);
        assert!(s.anchored());
        let (selected, _) = s.choose(4, 1, 2, 101, scope(1, 7, 1), |i| pids[i]);
        assert_eq!(selected[0], 0);
        s.verified_identity(10, EntityId(101), 101); // PID recycle
        assert!(!s.anchored());
        let _ = s.choose(4, 1, 2, 102, scope(1, 7, 1), |i| pids[i]);
        s.verified_identity(20, EntityId(200), 102);
        assert!(s.anchored());
        let _ = s.choose(4, 2, 2, 103, scope(1, 8, 1), |i| pids[i]); // new workload
        assert!(!s.anchored());
        s.verified_identity(30, EntityId(300), 103);
        assert!(s.anchored());
        s.reset_scope(); // optional off/source renewal
        assert!(!s.anchored());
        let _ = s.choose(4, 3, 2, 104, scope(2, 8, 2), |i| pids[i]);
        s.verified_identity(40, EntityId(400), 104);
        assert!(s.anchored());
        let _ = s.choose(
            4,
            0,
            2,
            104 + PROCESS_FACT_TTL_NS + 1,
            scope(2, 8, 2),
            |i| pids[i],
        );
        assert!(
            !s.anchored(),
            "silence beyond fact TTL is not continuous evidence"
        );
        assert!(s.stats().anchor_retired >= 2);
        let _ = s.choose(
            4,
            0,
            2,
            104 + PROCESS_FACT_TTL_NS + 2,
            scope(3, 8, 2),
            |i| pids[i],
        );
        s.verified_identity(10, EntityId(500), 104 + PROCESS_FACT_TTL_NS + 1);
        assert!(
            !s.anchored(),
            "stale receipt from prior selection cannot create model cohort"
        );
    }

    #[test]
    fn r90_no_extra_probe_even_under_many_pids_or_single_budget() {
        let pids: Vec<u32> = (1..=4_096).collect();
        let mut s = BoundedProcessSampler::default();
        for budget in [1, 2, 8] {
            let (selected, _) = s.choose(4_096, 100, budget, 10, scope(1, 7, 1), |i| pids[i]);
            assert_eq!(selected.len(), budget);
            assert_eq!(
                selected.len(),
                selected
                    .iter()
                    .copied()
                    .collect::<std::collections::BTreeSet<_>>()
                    .len()
            );
        }
        assert!(s.choose(0, 0, 8, 20, scope(1, 7, 1), |_| 0).0.is_empty());
        assert!(s.choose(1, 0, 8, 21, scope(1, 7, 1), |_| 2).0.len() <= 1);
        assert!(s
            .choose(8, 0, 8, 0, scope(1, 7, 1), |i| i as u32)
            .0
            .is_empty());
    }

    #[test]
    fn r90b_missing_anchor_receipt_is_counted_not_inferred_as_success() {
        let mut s = BoundedProcessSampler::default();
        let pids = [4_u32, 5, 6, 7];
        let (first, offset) = s.choose(4, 0, 2, 1_000_000_000, scope(1, 7, 1), |i| pids[i]);
        s.verified_identity(pids[first[0]], EntityId(100), 1_000_000_000);
        let (next, _) = s.choose(4, offset, 2, 3_400_000_000, scope(1, 7, 1), |i| pids[i]);
        assert_eq!(next[0], first[0]);
        assert_eq!(s.stats().anchor_scheduled, 1);
        assert_eq!(s.stats().anchor_verified, 0);
        // The owner observed a successful census refresh but no verified
        // kernel birth for its predeclared anchor. A later opportunity must
        // account for this unknown rather than silently filling it with zero.
        let _ = s.choose(4, offset, 2, 5_800_000_000, scope(1, 7, 1), |i| pids[i]);
        assert_eq!(s.stats().anchor_missed, 1);
        s.reset_scope();
        assert_eq!(s.stats().anchor_missed, 2);
    }

    #[test]
    fn joint_reserved_native_pid_does_not_starve_independent_cached_source1_forecast() {
        let pids = [11_u32, 12, 13, 14, 15];
        let mut sampler = BoundedProcessSampler::default();
        let scope = scope(1, 11, 2);
        let start = 100_000_000_000;
        let (initial, mut offset) = sampler.choose(pids.len(), 0, 2, start, scope, |i| pids[i]);
        assert_eq!(initial, vec![0, 1]);
        sampler.verified_identity(11, EntityId(501), start);
        assert_eq!(sampler.anchored_pid(EntityId(501)), Some(11));

        // A live Joint reservation consumes the second native RSS slot.
        // Cached sysinfo is only a candidate list: these selections are NOT
        // synthetic physical samples or fresh process census claims.
        let mut fair_pids = Vec::new();
        for opportunity in 1..=4 {
            let at = start + opportunity * 2_000_000_000;
            let (selected, next) =
                sampler
                    .choose_cached_excluding_pid(pids.len(), offset, 1, at, scope, 11, |i| pids[i]);
            assert_eq!(selected.len(), 1);
            assert_ne!(pids[selected[0]], 11);
            fair_pids.push(pids[selected[0]]);
            offset = next;
            // Joint's separately verified RSS keeps this anchor physically
            // fresh; the fair sample never impersonates that readback.
            sampler.refresh_anchor(EntityId(501), at);
        }
        assert_eq!(fair_pids.len(), 4);
        assert!(fair_pids.contains(&12));
        assert!(sampler.stats().fair_process_slots >= 5);
        assert_eq!(sampler.stats().refreshed_censuses, 1);
        assert_eq!(sampler.stats().cached_native_windows, 4);

        // A single-process population containing only the Joint anchor can
        // abstain without duplicate probes, false Source1 updates or looping.
        let (none, _) =
            sampler.choose_cached_excluding_pid(1, 0, 1, start + 9_000_000_000, scope, 11, |_| 11);
        assert!(none.is_empty());
        assert!(sampler
            .choose_cached(1, 0, 0, start + 10_000_000_000, scope, |_| 11)
            .0
            .is_empty());
    }
}

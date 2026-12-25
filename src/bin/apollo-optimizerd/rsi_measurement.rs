//! Join a permitted submission to its completed batch, never to a cached result
//! or to the time spent choosing/submitting a job. Memory only; no authority.
use apollo_engine::engine::gpu_imagination::{GpuImaginationBackend, GpuImaginationResult};
use apollo_engine::engine::webflow_types::{WebFlowEvent, WebFlowSource};
use std::hash::{DefaultHasher, Hash, Hasher};

pub type Arm = Option<(u64, u64, bool)>;
pub type Scope = (u64, u64, Option<u64>); // capabilities, GPU context, session

#[derive(Clone, Copy, PartialEq)]
struct Issue {
    cycle: u64,
    arm: Arm,
    scope: Scope,
}

#[derive(Clone, Copy)]
struct Ready {
    issue: Issue,
    cost_ms: f64,
    kind: u64,
    observed: bool,
}

#[derive(Default)]
pub struct WorkReceipts {
    issued: [Option<Issue>; 4],
    survival: Option<(
        Issue,
        apollo_engine::engine::cycle_snapshot::SnapshotId,
        u64,
    )>,
    // One retained receipt per cycle of the existing join window.
    ready: [Option<Ready>; 3],
    held: Option<usize>,
}

impl WorkReceipts {
    fn store_ready(&mut self, ready: Ready) {
        if let Some(slot) = self.ready.iter_mut().find(|slot| slot.is_none()) {
            *slot = Some(ready);
        }
        // A full window keeps the receipts already waiting for presentation.
    }
}

impl Ready {
    fn joinable(self, cycle: u64, arm: Arm, scope: Scope) -> bool {
        self.issue.scope == scope
            && self.issue.arm == arm
            && cycle
                .checked_sub(self.issue.cycle)
                .is_some_and(|delta| (1..=3).contains(&delta))
    }
}

fn fingerprint(v: impl Hash) -> u64 {
    let mut h = DefaultHasher::new();
    v.hash(&mut h);
    h.finish()
}

impl WorkReceipts {
    pub fn issue(&mut self, cycle: u64, arm: Arm, scope: Scope) {
        self.issued[(cycle % 4) as usize] = Some(Issue { cycle, arm, scope });
    }
    pub fn issue_survival(
        &mut self,
        cycle: u64,
        arm: Arm,
        scope: Scope,
        permit: &apollo_engine::engine::value_scheduler::JobPermit,
    ) {
        // A new offer may be declined while an earlier simulation is running.
        // Do not erase its attribution until its bounded observation horizon expires.
        if self
            .survival
            .is_none_or(|(old, _, _)| cycle.saturating_sub(old.cycle) > 3)
        {
            self.survival = Some((
                Issue { cycle, arm, scope },
                permit.snapshot_id,
                permit.workload_id,
            ));
        }
    }
    pub fn complete_survival(
        &mut self,
        permit: &apollo_engine::engine::value_scheduler::JobPermit,
        elapsed: u32,
        success: bool,
    ) {
        if !self
            .survival
            .is_some_and(|(_, key, _)| key == permit.snapshot_id)
        {
            return;
        }
        let (issue, _, workload) = self.survival.take().unwrap();
        if success && elapsed > 0 && elapsed <= 1_000_000 {
            self.store_ready(Ready {
                issue,
                cost_ms: f64::from(elapsed) / 1000.,
                kind: fingerprint(("survival-cpu", workload, issue.scope)),
                observed: false,
            });
        }
    }
    pub fn complete(&mut self, result: &GpuImaginationResult) {
        let slot = &mut self.issued[(result.generation % 4) as usize];
        if !slot.is_some_and(|i| i.cycle == result.generation) {
            return;
        }
        let issue = slot.take().unwrap();
        if result.error.is_some()
            || result.samples == 0
            || result.candidates.is_empty()
            || result.wall_time_ns == 0
            || result.wall_time_ns > 250_000_000
            || result.context_revision != issue.scope.1
            || !matches!(
                result.backend,
                GpuImaginationBackend::Metal | GpuImaginationBackend::CpuReference
            )
        {
            return;
        }
        let kind = fingerprint((
            result.backend.as_str(),
            result.workload.as_str(),
            result.samples,
            result.candidates.len(),
            issue.scope,
        ));
        self.store_ready(Ready {
            issue,
            cost_ms: result.wall_time_ns as f64 / 1e6,
            kind,
            observed: false,
        });
    }
    /// Completed work still inside the join window. A missing presentation
    /// delta must not erase it: mesh events are only the vitals admitted
    /// this cycle, and the receipt window already lasts three cycles.
    /// Unjoinable receipts are dropped here, same as `take`.
    pub fn pending(&mut self, cycle: u64, arm: Arm, scope: Scope) -> Option<(f64, u64, bool)> {
        self.held = None;
        for slot in &mut self.ready {
            if slot.is_some_and(|ready| !ready.joinable(cycle, arm, scope)) {
                *slot = None;
            }
        }
        let index = self
            .ready
            .iter()
            .enumerate()
            .filter_map(|(index, slot)| slot.map(|ready| (index, ready.issue.cycle)))
            .min_by_key(|(_, issue_cycle)| *issue_cycle)
            .map(|(index, _)| index)?;
        let ready = self.ready[index].as_mut()?;
        let first = !ready.observed;
        ready.observed = true;
        self.held = Some(index);
        Some((ready.cost_ms, ready.kind, first))
    }
    pub fn consume(&mut self) {
        if let Some(index) = self.held.take() {
            self.ready[index] = None;
        }
    }
    pub fn take(&mut self, cycle: u64, arm: Arm, scope: Scope) -> Option<(f64, u64)> {
        let pending = self.pending(cycle, arm, scope)?;
        self.consume();
        Some((pending.0, pending.1))
    }
}

/// A direct browser presentation delta, not the foreground's frame rate or
/// an OS-wide latency estimate. Refuse ambiguous multi-navigation reports.
pub fn presentation(events: &[WebFlowEvent]) -> Option<(f64, u64)> {
    let mut identity = None;
    let mut total = 0u64;
    let mut count = 0u64;
    for e in events
        .iter()
        .filter(|e| e.source == WebFlowSource::ExtensionVitals)
    {
        let Some(n) = e.metrics.interaction_count.filter(|n| *n > 0) else {
            continue;
        };
        if e.metrics.interactions_dropped.unwrap_or(0) > 0 {
            return None;
        }
        let ms = e.metrics.presentation_total_ms?;
        let key = fingerprint((
            e.browser_session_id.bytes(),
            e.tab_session_id.bytes(),
            e.navigation_id.bytes(),
        ));
        if identity.replace(key).is_some_and(|prev| prev != key) {
            return None;
        }
        total += u64::from(ms);
        count += u64::from(n);
    }
    Some((total as f64 / count as f64, identity?))
}

pub fn comparison_scope(work: u64, ux: u64) -> u64 {
    fingerprint((work, ux))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn presentation_is_a_measured_delta_with_one_navigation_not_a_zero_default() {
        use apollo_engine::engine::webflow_types::*;
        let id = |n| OpaqueId::new([n; 16]).unwrap();
        let mut e = WebFlowEvent {
            schema_version: WEBFLOW_SCHEMA_VERSION,
            browser_session_id: id(1),
            tab_session_id: id(2),
            navigation_id: id(3),
            sequence: 1,
            phase: WebFlowPhase::Vitals,
            source: WebFlowSource::ExtensionVitals,
            site_bucket: None,
            metrics: WebFlowMetrics {
                interaction_count: Some(2),
                presentation_total_ms: Some(24),
                ..Default::default()
            },
            transport: Default::default(),
            producer_kind: ProducerKind::ChromiumExtension,
            extension_version: None,
            bridge_version: None,
            feature_capabilities: Default::default(),
        };
        assert_eq!(presentation(std::slice::from_ref(&e)).unwrap().0, 12.0);
        let original = e.clone();
        e.navigation_id = id(4);
        assert!(presentation(&[original, e.clone()]).is_none());
        e.metrics.presentation_total_ms = None;
        assert!(presentation(std::slice::from_ref(&e)).is_none());
        e.metrics.presentation_total_ms = Some(0);
        assert_eq!(presentation(std::slice::from_ref(&e)).unwrap().0, 0.0);
        e.metrics.interactions_dropped = Some(1);
        assert!(presentation(&[e]).is_none());
    }

    #[test]
    fn selection_submission_and_stale_results_are_not_outcomes() {
        let scope = (1, 2, Some(3));
        let arm = Some((5, 9, true));
        let mut ledger = WorkReceipts::default();
        let result = GpuImaginationResult {
            generation: 10,
            context_revision: 2,
            backend: GpuImaginationBackend::Metal,
            samples: 100,
            wall_time_ns: 2_000_000,
            candidates: vec![Default::default()],
            ..Default::default()
        };
        ledger.issue(10, arm, scope);
        assert!(ledger.take(11, arm, scope).is_none());
        ledger.complete(&result);
        assert_eq!(ledger.take(12, arm, scope).unwrap().0, 2.0);
        ledger.complete(&result);
        assert!(ledger.take(12, arm, scope).is_none());
        ledger.issue(10, arm, scope);
        ledger.complete(&result);
        let held = ledger
            .pending(11, arm, scope)
            .expect("receipt stays pending");
        assert_eq!(held.0, 2.0);
        assert!(held.2);
        assert_eq!(
            ledger.pending(12, arm, scope).map(|pending| pending.2),
            Some(false)
        );
        assert_eq!(
            ledger.pending(13, arm, scope).map(|pending| pending.0),
            Some(2.0)
        );
        ledger.consume();
        assert!(ledger.pending(13, arm, scope).is_none());
        ledger.issue(10, arm, scope);
        ledger.complete(&result);
        assert!(ledger.pending(14, arm, scope).is_none());
        assert!(ledger.pending(12, arm, scope).is_none());
        ledger.issue(10, arm, scope);
        ledger.complete(&result);
        let first = ledger.pending(11, arm, scope).expect("first receipt");
        let mut later = result.clone();
        later.generation = 11;
        later.wall_time_ns = 3_000_000;
        ledger.issue(11, arm, scope);
        ledger.complete(&later);
        assert_eq!(
            ledger.pending(12, arm, scope).map(|pending| pending.0),
            Some(first.0)
        );
        ledger.consume();
        assert_eq!(
            ledger.pending(12, arm, scope).map(|pending| pending.0),
            Some(3.0)
        );
        ledger.consume();
        for (cycle, target, env) in [(14, arm, scope), (11, None, scope), (11, arm, (1, 2, None))] {
            ledger.issue(10, arm, scope);
            ledger.complete(&result);
            assert!(ledger.take(cycle, target, env).is_none());
        }
        assert!(presentation(&[]).is_none());
    }
}

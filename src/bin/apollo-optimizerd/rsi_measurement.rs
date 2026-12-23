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

#[derive(Default)]
pub struct WorkReceipts {
    issued: [Option<Issue>; 4],
    survival: Option<(
        Issue,
        apollo_engine::engine::cycle_snapshot::SnapshotId,
        u64,
    )>,
    ready: Option<(Issue, f64, u64)>,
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
            self.ready = Some((
                issue,
                f64::from(elapsed) / 1000.,
                fingerprint(("survival-cpu", workload, issue.scope)),
            ));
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
        self.ready = Some((issue, result.wall_time_ns as f64 / 1e6, kind));
    }
    pub fn take(&mut self, cycle: u64, arm: Arm, scope: Scope) -> Option<(f64, u64)> {
        let (i, cost, kind) = self.ready.take()?;
        (i.scope == scope && i.arm == arm && (1..=3).contains(&cycle.checked_sub(i.cycle)?))
            .then_some((cost, kind))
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
        for (cycle, target, env) in [(14, arm, scope), (11, None, scope), (11, arm, (1, 2, None))] {
            ledger.issue(10, arm, scope);
            ledger.complete(&result);
            assert!(ledger.take(cycle, target, env).is_none());
        }
        assert!(presentation(&[]).is_none());
    }
}

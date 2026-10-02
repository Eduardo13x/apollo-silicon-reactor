//! Scoped metric projections and reconciliation (plan C04).

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum EventKind {
    Proposal,
    Admission,
    Application,
    Error,
    Restoration,
    Evaluation,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MetricEvent {
    pub event_id: String,
    pub intervention_id: String,
    pub attempt_id: Option<String>,
    pub kind: EventKind,
    pub monotonic_ns: u64,
    /// Legacy events without verifiable scope must not enter new rates.
    pub legacy: bool,
    pub scope_label: Option<String>,
    pub criterion: Option<String>,
    pub pass: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopeWindowSpec {
    pub label: String,
    pub start_monotonic_ns: u64,
    pub end_monotonic_ns: u64,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ScopedMetrics {
    pub proposals: u64,
    pub admissions: u64,
    pub applications: u64,
    pub errors: u64,
    pub restorations: u64,
    pub evaluations: u64,
    pub pass_by_criterion: BTreeMap<String, u64>,
    pub fail_by_criterion: BTreeMap<String, u64>,
    pub duplicate_event_ids: u64,
    pub late_arrivals_ignored: u64,
    pub legacy_excluded: u64,
    pub checkpoint_monotonic_ns: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ReconciliationReport {
    pub matches: bool,
    pub projected: ScopedMetrics,
    pub expected: ScopedMetrics,
    pub notes: Vec<String>,
}

fn in_window(ev: &MetricEvent, window: &ScopeWindowSpec) -> bool {
    ev.monotonic_ns >= window.start_monotonic_ns && ev.monotonic_ns <= window.end_monotonic_ns
}

/// Project events into scoped counters. Dedup by `event_id`. Events after
/// `checkpoint_monotonic_ns` count as late arrivals and are ignored for the
/// projection (concurrent readers share the same checkpoint).
pub fn project(
    events: &[MetricEvent],
    window: &ScopeWindowSpec,
    checkpoint_monotonic_ns: u64,
) -> ScopedMetrics {
    let mut out = ScopedMetrics {
        checkpoint_monotonic_ns,
        ..ScopedMetrics::default()
    };
    let mut seen: BTreeSet<String> = BTreeSet::new();
    for ev in events {
        if ev.legacy || ev.scope_label.is_none() {
            out.legacy_excluded += 1;
            continue;
        }
        if ev.monotonic_ns > checkpoint_monotonic_ns {
            out.late_arrivals_ignored += 1;
            continue;
        }
        if !in_window(ev, window) {
            continue;
        }
        if !seen.insert(ev.event_id.clone()) {
            out.duplicate_event_ids += 1;
            continue;
        }
        match ev.kind {
            EventKind::Proposal => out.proposals += 1,
            EventKind::Admission => out.admissions += 1,
            EventKind::Application => out.applications += 1,
            EventKind::Error => out.errors += 1,
            EventKind::Restoration => out.restorations += 1,
            EventKind::Evaluation => {
                out.evaluations += 1;
                if let (Some(crit), Some(pass)) = (ev.criterion.as_ref(), ev.pass) {
                    let map = if pass {
                        &mut out.pass_by_criterion
                    } else {
                        &mut out.fail_by_criterion
                    };
                    *map.entry(crit.clone()).or_insert(0) += 1;
                }
            }
        }
    }
    out
}

pub fn reconcile_projection(
    events: &[MetricEvent],
    window: &ScopeWindowSpec,
    checkpoint_monotonic_ns: u64,
    expected: &ScopedMetrics,
) -> ReconciliationReport {
    let projected = project(events, window, checkpoint_monotonic_ns);
    let mut notes = Vec::new();
    if projected.proposals != expected.proposals {
        notes.push(format!(
            "proposals {} != {}",
            projected.proposals, expected.proposals
        ));
    }
    if projected.admissions != expected.admissions {
        notes.push(format!(
            "admissions {} != {}",
            projected.admissions, expected.admissions
        ));
    }
    if projected.applications != expected.applications {
        notes.push(format!(
            "applications {} != {}",
            projected.applications, expected.applications
        ));
    }
    if projected.errors != expected.errors {
        notes.push(format!(
            "errors {} != {}",
            projected.errors, expected.errors
        ));
    }
    if projected.restorations != expected.restorations {
        notes.push(format!(
            "restorations {} != {}",
            projected.restorations, expected.restorations
        ));
    }
    if projected.evaluations != expected.evaluations {
        notes.push(format!(
            "evaluations {} != {}",
            projected.evaluations, expected.evaluations
        ));
    }
    if projected.pass_by_criterion != expected.pass_by_criterion
        || projected.fail_by_criterion != expected.fail_by_criterion
    {
        notes.push("criterion pass/fail maps diverge".into());
    }
    if projected.duplicate_event_ids != expected.duplicate_event_ids {
        notes.push(format!(
            "duplicates {} != {}",
            projected.duplicate_event_ids, expected.duplicate_event_ids
        ));
    }
    ReconciliationReport {
        matches: notes.is_empty()
            && projected.late_arrivals_ignored == expected.late_arrivals_ignored
            && projected.legacy_excluded == expected.legacy_excluded,
        projected,
        expected: expected.clone(),
        notes,
    }
}

/// cand984-style aggregate: never report a single rate when pass/fail share
/// a candidate without criterion dimensions — emit inconsistency instead.
pub fn explain_candidate_pass_fail(
    candidate_id: &str,
    pass: u64,
    fail: u64,
    dimensions: &[(String, u64, u64)],
) -> Result<String, String> {
    let dim_pass: u64 = dimensions.iter().map(|(_, p, _)| *p).sum();
    let dim_fail: u64 = dimensions.iter().map(|(_, _, f)| *f).sum();
    if dimensions.is_empty() {
        return Err(format!(
            "inconsistency:{candidate_id}:pass{pass}/fail{fail}:no-dimensions"
        ));
    }
    if dim_pass != pass || dim_fail != fail {
        return Err(format!(
            "inconsistency:{candidate_id}:aggregate pass{pass}/fail{fail} != dimensions pass{dim_pass}/fail{dim_fail}"
        ));
    }
    Ok(format!(
        "{candidate_id}:pass{pass}/fail{fail}:dims={}",
        dimensions.len()
    ))
}

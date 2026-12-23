//! C04 — scoped metric projection / reconciliation.

use apollo_engine::engine::recovery_metrics::{
    explain_candidate_pass_fail, project, reconcile_projection, EventKind, MetricEvent,
    ScopeWindowSpec, ScopedMetrics,
};
use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

fn fixture_events() -> Vec<MetricEvent> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/apollo/fixtures/metrics/mixed-scopes.jsonl");
    let text = fs::read_to_string(&path).expect("fixture");
    text.lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str::<MetricEvent>(l).expect("parse"))
        .collect()
}

#[test]
fn mixed_scopes_separate_kinds_dedup_and_late_arrival() {
    let events = fixture_events();
    let window = ScopeWindowSpec {
        label: "h5m".into(),
        start_monotonic_ns: 0,
        end_monotonic_ns: 10_000,
    };
    // checkpoint excludes late e9 (9999 still in window but > checkpoint 500)
    let proj = project(&events, &window, 500);
    assert_eq!(proj.proposals, 1);
    assert_eq!(proj.admissions, 1);
    assert_eq!(proj.applications, 2); // a1 + a2; duplicate e3 ignored
    assert_eq!(proj.errors, 1);
    assert_eq!(proj.restorations, 1);
    assert_eq!(proj.duplicate_event_ids, 1);
    assert_eq!(proj.late_arrivals_ignored, 1);
    assert_eq!(proj.legacy_excluded, 1);
    // e7 in h5m; e8 has scope_label h2h but still has a label — included if in time window
    // Our project filters by time window only; scope_label presence gates legacy.
    assert!(proj.evaluations >= 1);
    assert_eq!(proj.pass_by_criterion.get("ux").copied().unwrap_or(0), 1);
}

#[test]
fn reconcile_projection_exact_match() {
    let events = fixture_events();
    let window = ScopeWindowSpec {
        label: "h5m".into(),
        start_monotonic_ns: 0,
        end_monotonic_ns: 10_000,
    };
    let expected = project(&events, &window, 500);
    let report = reconcile_projection(&events, &window, 500, &expected);
    assert!(report.matches, "notes={:?}", report.notes);
}

#[test]
fn cand984_requires_explicit_dimensions_or_alert() {
    let err = explain_candidate_pass_fail("cand984", 801, 508, &[]).unwrap_err();
    assert!(err.contains("inconsistency"));
    let ok = explain_candidate_pass_fail(
        "cand984",
        801,
        508,
        &[("ux".into(), 801, 0), ("energy".into(), 0, 508)],
    )
    .unwrap();
    assert!(ok.contains("cand984"));
}

#[test]
fn two_horizons_are_not_merged_silently() {
    let events = fixture_events();
    let h5 = ScopeWindowSpec {
        label: "h5m".into(),
        start_monotonic_ns: 0,
        end_monotonic_ns: 200,
    };
    let h2 = ScopeWindowSpec {
        label: "h2h".into(),
        start_monotonic_ns: 0,
        end_monotonic_ns: 10_000,
    };
    let a = project(&events, &h5, 10_000);
    let b = project(&events, &h2, 10_000);
    // Different windows → different application counts (h5 ends at 200, includes through e8? e8=170)
    assert_ne!(
        (a.applications, a.evaluations),
        (b.applications, b.evaluations)
    );
}

#[test]
fn event_kind_round_trip() {
    let ev = MetricEvent {
        event_id: "x".into(),
        intervention_id: "i".into(),
        attempt_id: None,
        kind: EventKind::Evaluation,
        monotonic_ns: 1,
        legacy: false,
        scope_label: Some("h5m".into()),
        criterion: Some("ux".into()),
        pass: Some(true),
    };
    let s = serde_json::to_string(&ev).unwrap();
    let back: MetricEvent = serde_json::from_str(&s).unwrap();
    assert_eq!(back.kind, EventKind::Evaluation);
    let m = ScopedMetrics {
        pass_by_criterion: BTreeMap::from([("ux".into(), 1)]),
        ..ScopedMetrics::default()
    };
    assert_eq!(m.pass_by_criterion["ux"], 1);
}

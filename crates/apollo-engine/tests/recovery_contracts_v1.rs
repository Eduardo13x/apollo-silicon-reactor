//! C01 recovery contracts — MetricValue / Evaluation / Receipt / scope.
//!
//! Locks semantics from docs/superpowers/plans/2026-10-01-apollo-robust-architecture.md §4.

use apollo_engine::engine::recovery_contracts::{
    reject_receipt_as_evaluation_benefit, validate_evaluation, validate_metric_value,
    validate_receipt_not_evaluation, validate_scope, ActionReceipt, Evaluation, EvaluationState,
    ExecutionState, MetricDirection, MetricState, MetricUnit, MetricValue, SchemaVersion,
    ScopeWindow,
};

#[test]
fn unknown_is_not_zero() {
    let missing = MetricValue {
        metric_id: "boosts_applied".into(),
        value: None,
        unit: MetricUnit::Count,
        direction: MetricDirection::HigherIsMoreActuation,
        state: MetricState::Missing,
        source: "runtime_metrics".into(),
        monotonic_ts_ns: 1,
        uncertainty: None,
    };
    assert!(validate_metric_value(&missing).is_ok());
    assert_ne!(missing.as_display_number(), Some(0.0));
    assert!(missing.as_display_number().is_none());

    let unsupported = MetricValue {
        state: MetricState::Unsupported,
        ..missing.clone()
    };
    assert!(validate_metric_value(&unsupported).is_ok());
    assert!(unsupported.as_display_number().is_none());

    let forged_zero = MetricValue {
        value: Some(0.0),
        state: MetricState::Missing,
        ..missing
    };
    assert!(validate_metric_value(&forged_zero).is_err());
}

#[test]
fn metric_requires_unit_and_direction() {
    let bare = MetricValue {
        metric_id: "ais".into(),
        value: Some(90.0),
        unit: MetricUnit::Unspecified,
        direction: MetricDirection::Unspecified,
        state: MetricState::Valid,
        source: "runtime_metrics".into(),
        monotonic_ts_ns: 2,
        uncertainty: None,
    };
    assert!(validate_metric_value(&bare).is_err());

    let ok = MetricValue {
        unit: MetricUnit::Score0To100,
        direction: MetricDirection::HigherIsBetter,
        ..bare
    };
    assert!(validate_metric_value(&ok).is_ok());
}

#[test]
fn evaluation_is_not_receipt() {
    let receipt = ActionReceipt {
        intervention_id: "int-1".into(),
        attempt_id: "att-1".into(),
        target_pid: 1,
        execution_state: ExecutionState::AppliedVerified,
        schema: SchemaVersion::V1,
    };
    let complete = Evaluation {
        evaluation_id: "ev-1".into(),
        intervention_id: "int-1".into(),
        metric_id: "boosts_applied".into(),
        horizon: ScopeWindow {
            label: "last_5m".into(),
            start_monotonic_ns: 0,
            end_monotonic_ns: 300_000_000_000,
            schema: SchemaVersion::V1,
        },
        objective: "reduce_memory_pressure".into(),
        unit: MetricUnit::Count,
        provenance: "journal.jsonl".into(),
        state: EvaluationState::Valid,
        schema: SchemaVersion::V1,
        benefit: Some(1.0),
    };

    assert!(validate_receipt_not_evaluation(&receipt).is_ok());
    assert!(validate_evaluation(&complete).is_ok());
    assert_ne!(receipt.contract_kind(), complete.contract_kind());

    let benefit_from_receipt_shape = Evaluation {
        benefit: Some(1.0),
        state: EvaluationState::Valid,
        objective: String::new(),
        unit: MetricUnit::Unspecified,
        provenance: String::new(),
        horizon: ScopeWindow {
            label: "last_5m".into(),
            start_monotonic_ns: 0,
            end_monotonic_ns: 300_000_000_000,
            schema: SchemaVersion::V1,
        },
        ..complete.clone()
    };
    assert!(validate_evaluation(&benefit_from_receipt_shape).is_err());
    assert!(reject_receipt_as_evaluation_benefit(&receipt, &benefit_from_receipt_shape).is_err());
    assert!(reject_receipt_as_evaluation_benefit(&receipt, &complete).is_ok());
}

#[test]
fn scope_requires_window_and_version() {
    let bad = ScopeWindow {
        label: "last_5m".into(),
        start_monotonic_ns: 10,
        end_monotonic_ns: 5,
        schema: SchemaVersion::Unspecified,
    };
    assert!(validate_scope(&bad).is_err());

    let ok = ScopeWindow {
        label: "last_5m".into(),
        start_monotonic_ns: 0,
        end_monotonic_ns: 300_000_000_000,
        schema: SchemaVersion::V1,
    };
    assert!(validate_scope(&ok).is_ok());
}

#[test]
fn valid_benefit_round_trip_requires_objective_unit_horizon_provenance() {
    let eval = Evaluation {
        evaluation_id: "ev-2".into(),
        intervention_id: "int-2".into(),
        metric_id: "memory_pressure".into(),
        horizon: ScopeWindow {
            label: "episode".into(),
            start_monotonic_ns: 100,
            end_monotonic_ns: 200,
            schema: SchemaVersion::V1,
        },
        objective: "keep_pressure_below_survival".into(),
        unit: MetricUnit::Ratio01,
        provenance: "decision_ledger".into(),
        state: EvaluationState::Valid,
        schema: SchemaVersion::V1,
        benefit: Some(-0.05),
    };
    let json = serde_json::to_string(&eval).expect("serialize");
    let back: Evaluation = serde_json::from_str(&json).expect("deserialize");
    assert_eq!(back, eval);
    assert!(validate_evaluation(&back).is_ok());
}

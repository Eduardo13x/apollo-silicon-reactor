//! Versioned recovery decision/effect contracts (plan C01).
//!
//! JSON Schema companions live under `schemas/apollo/v1/`.
//! These types are the native validators; they do not replace production
//! RuntimeMetrics yet — they freeze semantics so unknown ≠ 0 and
//! Evaluation ≠ ActionReceipt.

use serde::{Deserialize, Serialize};

/// Schema identity for recovery contract payloads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SchemaVersion {
    Unspecified,
    V1,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MetricState {
    Valid,
    Missing,
    Stale,
    Unsupported,
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MetricUnit {
    Unspecified,
    Count,
    Ratio01,
    Score0To100,
    Bytes,
    Nanoseconds,
    Watts,
    Celsius,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MetricDirection {
    Unspecified,
    HigherIsBetter,
    LowerIsBetter,
    HigherIsMoreActuation,
    Neutral,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MetricValue {
    pub metric_id: String,
    pub value: Option<f64>,
    pub unit: MetricUnit,
    pub direction: MetricDirection,
    pub state: MetricState,
    pub source: String,
    pub monotonic_ts_ns: u64,
    pub uncertainty: Option<f64>,
}

impl MetricValue {
    /// Numeric projection for UI/benefit math. Non-VALID never yields a number
    /// (including zero) — callers must render Unknown / Missing explicitly.
    pub fn as_display_number(&self) -> Option<f64> {
        match self.state {
            MetricState::Valid => self.value.filter(|v| v.is_finite()),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ExecutionState {
    Proposed,
    Denied,
    AppliedVerified,
    Failed,
    Uncertain,
    Restored,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActionReceipt {
    pub intervention_id: String,
    pub attempt_id: String,
    pub target_pid: i32,
    pub execution_state: ExecutionState,
    pub schema: SchemaVersion,
}

impl ActionReceipt {
    pub fn contract_kind(&self) -> &'static str {
        "action-receipt"
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum EvaluationState {
    Pending,
    Valid,
    Insufficient,
    Censored,
    Invalid,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScopeWindow {
    pub label: String,
    pub start_monotonic_ns: u64,
    pub end_monotonic_ns: u64,
    pub schema: SchemaVersion,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Evaluation {
    pub evaluation_id: String,
    pub intervention_id: String,
    pub metric_id: String,
    pub horizon: ScopeWindow,
    pub objective: String,
    pub unit: MetricUnit,
    pub provenance: String,
    pub state: EvaluationState,
    pub schema: SchemaVersion,
    /// Only meaningful when `state == Valid` and validators pass.
    pub benefit: Option<f64>,
}

impl Evaluation {
    pub fn contract_kind(&self) -> &'static str {
        "evaluation"
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContractError {
    ValidRequiresValue,
    NonValidMustNotCarryValue,
    UnitRequired,
    DirectionRequired,
    ScopeWindowInvalid,
    ScopeVersionRequired,
    EvaluationIncomplete,
    EvaluationIsNotReceipt,
    IncompatibleSchema,
}

impl std::fmt::Display for ContractError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ValidRequiresValue => write!(f, "VALID metric requires a finite value"),
            Self::NonValidMustNotCarryValue => {
                write!(f, "non-VALID metric must not carry a numeric value")
            }
            Self::UnitRequired => write!(f, "metric unit is required"),
            Self::DirectionRequired => write!(f, "metric direction is required"),
            Self::ScopeWindowInvalid => write!(f, "scope window end must be >= start and labeled"),
            Self::ScopeVersionRequired => write!(f, "scope requires an explicit schema version"),
            Self::EvaluationIncomplete => {
                write!(
                    f,
                    "VALID evaluation requires objective, unit, horizon, and provenance"
                )
            }
            Self::EvaluationIsNotReceipt => {
                write!(f, "ActionReceipt is not an Evaluation")
            }
            Self::IncompatibleSchema => write!(f, "incompatible schema version"),
        }
    }
}

impl std::error::Error for ContractError {}

pub fn validate_metric_value(m: &MetricValue) -> Result<(), ContractError> {
    match m.state {
        MetricState::Valid => {
            let Some(v) = m.value else {
                return Err(ContractError::ValidRequiresValue);
            };
            if !v.is_finite() {
                return Err(ContractError::ValidRequiresValue);
            }
            if m.unit == MetricUnit::Unspecified {
                return Err(ContractError::UnitRequired);
            }
            if m.direction == MetricDirection::Unspecified {
                return Err(ContractError::DirectionRequired);
            }
            Ok(())
        }
        MetricState::Missing
        | MetricState::Stale
        | MetricState::Unsupported
        | MetricState::Error => {
            if m.value.is_some() {
                return Err(ContractError::NonValidMustNotCarryValue);
            }
            Ok(())
        }
    }
}

pub fn validate_scope(w: &ScopeWindow) -> Result<(), ContractError> {
    if w.schema == SchemaVersion::Unspecified {
        return Err(ContractError::ScopeVersionRequired);
    }
    if w.label.is_empty() || w.end_monotonic_ns < w.start_monotonic_ns {
        return Err(ContractError::ScopeWindowInvalid);
    }
    Ok(())
}

pub fn validate_evaluation(e: &Evaluation) -> Result<(), ContractError> {
    if e.schema == SchemaVersion::Unspecified {
        return Err(ContractError::IncompatibleSchema);
    }
    validate_scope(&e.horizon)?;
    if e.state == EvaluationState::Valid {
        if e.objective.is_empty()
            || e.provenance.is_empty()
            || e.unit == MetricUnit::Unspecified
            || e.benefit.is_none()
        {
            return Err(ContractError::EvaluationIncomplete);
        }
        if let Some(b) = e.benefit {
            if !b.is_finite() {
                return Err(ContractError::EvaluationIncomplete);
            }
        }
    }
    Ok(())
}

/// Receipts record execution; they never certify benefit. Callers that need a
/// benefit claim must construct and validate an [`Evaluation`].
pub fn validate_receipt_not_evaluation(r: &ActionReceipt) -> Result<(), ContractError> {
    if r.schema == SchemaVersion::Unspecified {
        return Err(ContractError::IncompatibleSchema);
    }
    if r.contract_kind() == "evaluation" {
        return Err(ContractError::EvaluationIsNotReceipt);
    }
    Ok(())
}

/// Reject treating a receipt execution state as a VALID evaluation benefit.
pub fn reject_receipt_as_evaluation_benefit(
    receipt: &ActionReceipt,
    claimed: &Evaluation,
) -> Result<(), ContractError> {
    validate_receipt_not_evaluation(receipt)?;
    if claimed.contract_kind() == receipt.contract_kind() {
        return Err(ContractError::EvaluationIsNotReceipt);
    }
    if claimed.state == EvaluationState::Valid
        && claimed.benefit.is_some()
        && (claimed.objective.is_empty()
            || claimed.provenance.is_empty()
            || claimed.unit == MetricUnit::Unspecified)
    {
        return Err(ContractError::EvaluationIsNotReceipt);
    }
    validate_evaluation(claimed)
}

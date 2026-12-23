//! Closed, typed expression catalog for research on already-authorized
//! numerical observations. No execution strings, scripts, network or FFI.

use serde::{Deserialize, Serialize};

use super::types::{DescriptorId, SourceId, Unit};

pub const MAX_OPERATIONS: usize = 16;
pub const MAX_INPUTS: usize = 8;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum Transform {
    Input {
        index: u8,
    },
    Clamp {
        node: u8,
        minimum: f64,
        maximum: f64,
    },
    Delta {
        newer: u8,
        older: u8,
    },
    Rate {
        change: u8,
        elapsed: u8,
    },
    Ema {
        node: u8,
        alpha: f64,
    },
    CompareAbove {
        node: u8,
        threshold: f64,
    },
    Both {
        left: u8,
        right: u8,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExpansionManifest {
    pub schema_version: u16,
    pub source: SourceId,
    pub inputs: Vec<DescriptorId>,
    pub operations: Vec<Transform>,
    pub output: u8,
    pub budget_us: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExpansionError {
    Schema,
    Budget,
    InvalidGraph,
    UnitMismatch,
    UnauthorizedSource,
    NonFinite,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NumericSample {
    pub value: f64,
    pub unit: Unit,
}

impl ExpansionManifest {
    pub fn ema(source: SourceId, descriptor: DescriptorId) -> Self {
        Self {
            schema_version: 1,
            source,
            inputs: vec![descriptor],
            operations: vec![
                Transform::Input { index: 0 },
                Transform::Ema {
                    node: 0,
                    alpha: 0.35,
                },
            ],
            output: 1,
            budget_us: 20,
        }
    }

    /// `registered` maps allowed input IDs to exact units from the
    /// authoritative FactRegistry for this source. A declaration cannot add
    /// sensors by naming an unknown ID.
    pub fn validate(
        &self,
        registered: impl Fn(DescriptorId) -> Option<Unit>,
    ) -> Result<Unit, ExpansionError> {
        if self.schema_version != 1 || self.source.0 == 0 {
            return Err(ExpansionError::Schema);
        }
        if self.budget_us == 0
            || self.budget_us > 100
            || self.inputs.is_empty()
            || self.inputs.len() > MAX_INPUTS
            || self.operations.is_empty()
            || self.operations.len() > MAX_OPERATIONS
        {
            return Err(ExpansionError::Budget);
        }
        let mut units = Vec::with_capacity(self.operations.len());
        for (index, operation) in self.operations.iter().enumerate() {
            let prior = |node: u8| {
                units
                    .get(node as usize)
                    .copied()
                    .filter(|_| (node as usize) < index)
            };
            let unit = match *operation {
                Transform::Input { index } => {
                    let descriptor = self
                        .inputs
                        .get(index as usize)
                        .ok_or(ExpansionError::InvalidGraph)?;
                    registered(*descriptor).ok_or(ExpansionError::UnauthorizedSource)?
                }
                Transform::Clamp {
                    node,
                    minimum,
                    maximum,
                } => {
                    if !minimum.is_finite() || !maximum.is_finite() || minimum > maximum {
                        return Err(ExpansionError::NonFinite);
                    }
                    prior(node).ok_or(ExpansionError::InvalidGraph)?
                }
                Transform::Delta { newer, older } => {
                    let a = prior(newer).ok_or(ExpansionError::InvalidGraph)?;
                    if prior(older) != Some(a) {
                        return Err(ExpansionError::UnitMismatch);
                    }
                    a
                }
                Transform::Rate { change, elapsed } => {
                    let a = prior(change).ok_or(ExpansionError::InvalidGraph)?;
                    if prior(elapsed) != Some(Unit::Milliseconds) {
                        return Err(ExpansionError::UnitMismatch);
                    }
                    match a {
                        Unit::Bytes => Unit::BytesPerSecond,
                        _ => return Err(ExpansionError::UnitMismatch),
                    }
                }
                Transform::Ema { node, alpha } => {
                    if !alpha.is_finite() || !(0.0..=1.0).contains(&alpha) {
                        return Err(ExpansionError::NonFinite);
                    }
                    prior(node).ok_or(ExpansionError::InvalidGraph)?
                }
                Transform::CompareAbove { node, threshold } => {
                    if !threshold.is_finite() {
                        return Err(ExpansionError::NonFinite);
                    }
                    prior(node).ok_or(ExpansionError::InvalidGraph)?;
                    Unit::Boolean
                }
                Transform::Both { left, right } => {
                    if prior(left) != Some(Unit::Boolean) || prior(right) != Some(Unit::Boolean) {
                        return Err(ExpansionError::UnitMismatch);
                    }
                    Unit::Boolean
                }
            };
            units.push(unit);
        }
        units
            .get(self.output as usize)
            .copied()
            .ok_or(ExpansionError::InvalidGraph)
    }

    /// Missing data remains None through every operator. The caller provides
    /// the prior model value from a matching generation; if unknown, EMA
    /// remains unavailable rather than starting from a synthetic zero.
    pub fn evaluate(
        &self,
        samples: &[Option<NumericSample>],
        prior_ema: Option<f64>,
        registered: impl Fn(DescriptorId) -> Option<Unit>,
    ) -> Result<Option<NumericSample>, ExpansionError> {
        let expected = self.validate(&registered)?;
        if samples.len() != self.inputs.len() {
            return Err(ExpansionError::InvalidGraph);
        }
        for (index, sample) in samples.iter().enumerate() {
            if let Some(sample) = sample {
                if !sample.value.is_finite() || registered(self.inputs[index]) != Some(sample.unit)
                {
                    return Err(ExpansionError::UnitMismatch);
                }
            }
        }
        let mut values: Vec<Option<NumericSample>> = Vec::with_capacity(self.operations.len());
        for operation in &self.operations {
            let get = |node: u8| values.get(node as usize).copied().flatten();
            let value = match *operation {
                Transform::Input { index } => samples[index as usize],
                Transform::Clamp {
                    node,
                    minimum,
                    maximum,
                } => get(node).map(|s| NumericSample {
                    value: s.value.clamp(minimum, maximum),
                    unit: s.unit,
                }),
                Transform::Delta { newer, older } => {
                    get(newer).zip(get(older)).map(|(a, b)| NumericSample {
                        value: a.value - b.value,
                        unit: a.unit,
                    })
                }
                Transform::Rate { change, elapsed } => get(change)
                    .zip(get(elapsed))
                    .filter(|(_, time)| time.value > 0.0)
                    .map(|(a, b)| NumericSample {
                        value: a.value * 1000.0 / b.value,
                        unit: Unit::BytesPerSecond,
                    }),
                Transform::Ema { node, alpha } => get(node)
                    .zip(prior_ema.filter(|value| value.is_finite()))
                    .map(|(s, prev)| NumericSample {
                        value: alpha * s.value + (1.0 - alpha) * prev,
                        unit: s.unit,
                    }),
                Transform::CompareAbove { node, threshold } => get(node).map(|s| NumericSample {
                    value: f64::from(s.value > threshold),
                    unit: Unit::Boolean,
                }),
                Transform::Both { left, right } => {
                    get(left).zip(get(right)).map(|(a, b)| NumericSample {
                        value: f64::from(a.value > 0.0 && b.value > 0.0),
                        unit: Unit::Boolean,
                    })
                }
            };
            if value.is_some_and(|s| !s.value.is_finite()) {
                return Err(ExpansionError::NonFinite);
            }
            values.push(value);
        }
        let result = values[self.output as usize];
        if result.is_some_and(|r| r.unit != expected) {
            return Err(ExpansionError::UnitMismatch);
        }
        Ok(result)
    }
}

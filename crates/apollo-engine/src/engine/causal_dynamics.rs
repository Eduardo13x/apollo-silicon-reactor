//! Compact causal latent-dynamics ensemble for the World Model.
//!
//! The model learns Gold-only, counterfactual-adjusted state transitions. A
//! bounded deterministic ensemble predicts in a normalized joint-state space;
//! prequential validation (predict before update) decides whether its output is
//! exploratory or mature enough to join the authoritative ranking lane.
//!
//! This is intentionally a small online model rather than a general neural
//! runtime. It provides the useful JEPA/RSSM properties for Apollo's domain:
//! predicting a target-state embedding, conditioning on the current state and
//! action, maintaining uncertainty, and rolling the model forward under MPC.

use std::collections::BTreeMap;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::engine::credit_assignment::AttributionConfidence;
use crate::engine::evidence::EvidenceId;
use crate::engine::evidence_promotion::EvidencePromotion;
use crate::engine::installation_identity::InstallationId;
use crate::engine::telemetry_medallion::{
    EvidenceProvenance, HardwareRegime, TelemetryContextSummary, WorldStateDelta,
    WORLD_AXIS_APOLLO_COST, WORLD_AXIS_APOLLO_FAILURE, WORLD_AXIS_COMPRESSOR, WORLD_AXIS_CPU,
    WORLD_AXIS_ENERGY, WORLD_AXIS_FLUIDITY, WORLD_AXIS_GPU, WORLD_AXIS_IO_ACTIVITY,
    WORLD_AXIS_JITTER, WORLD_AXIS_LATENCY, WORLD_AXIS_NET_DROP, WORLD_AXIS_NET_RETRANSMIT,
    WORLD_AXIS_OOM, WORLD_AXIS_PRESSURE, WORLD_AXIS_REFAULT, WORLD_AXIS_STALL,
    WORLD_AXIS_SWAP_RATE, WORLD_AXIS_THERMAL, WORLD_AXIS_THRASHING, WORLD_AXIS_WINDOWSERVER,
    WORLD_STATE_DIM,
};

const SCHEMA_VERSION: u32 = 2;
const LEGACY_STATE_DIM: usize = 7;
const V1_STATE_DIM: usize = 8;
const STATE_DIM: usize = WORLD_STATE_DIM;
const LEGACY_FEATURE_DIM: usize = 12;
const V1_FEATURE_DIM: usize = 13;
// Keep the historic 13 columns in-place, append 12 new resource values and
// one explicit availability bit per output. This stays linear/bounded and
// avoids an O(N²) feature-cross explosion.
const FEATURE_DIM: usize = V1_FEATURE_DIM + (STATE_DIM - V1_STATE_DIM) + STATE_DIM + 3;
const ENSEMBLE_SIZE: usize = 5;
const MAX_ACTION_MODELS: usize = 256;
const MAX_BASELINE_MODELS: usize = 16;
const MAX_MODEL_KEY_BYTES: usize = 2_048;
const MAX_WORKLOAD_KEY_BYTES: usize = 256;
const PUBLICATION_CADENCE: u64 = 8;
const MODEL_HALF_LIFE_SECS: f64 = 7.0 * 24.0 * 60.0 * 60.0;
const EVIDENCE_CAP: f64 = 256.0;
const MIN_PREDICTION_EVIDENCE: f64 = 4.0;
const MIN_PREDICTION_QUALITY: f64 = 0.85;
const MIN_AUTHORITATIVE_EVIDENCE: f64 = 16.0;
const MIN_AUTHORITATIVE_VALIDATIONS: u32 = 12;
const MIN_AUTHORITATIVE_QUALITY: f64 = 0.90;
const MAX_AUTHORITATIVE_MAE: f64 = 0.08;
const MIN_AUTHORITATIVE_COVERAGE: f64 = 0.60;
const MAX_AUTHORITATIVE_UNCERTAINTY: f64 = 0.12;
const MIN_RANKING_EVIDENCE: f64 = 8.0;
const MIN_RANKING_VALIDATIONS: u32 = 4;
const MAX_RANKING_MAE: f64 = 0.15;
const MIN_RANKING_COVERAGE: f64 = 0.40;
const MAX_RANKING_UNCERTAINTY: f64 = 0.25;
const MAX_CAUSAL_EDGES: usize = 256;
const MAX_EDGE_CONTEXTS: usize = 8;
const MAX_EDGE_EVIDENCE_IDS: usize = 16;
const MAX_EDGE_PASSIVE_SAMPLES: usize = 32;
const MIN_INTERVENTIONAL_CONFIDENCE: f64 = 0.75;

fn systemic_support_eligible(supported_axes: u32) -> bool {
    let experience_or_stability = WorldStateDelta::axis_bit(WORLD_AXIS_FLUIDITY)
        | WorldStateDelta::axis_bit(WORLD_AXIS_LATENCY)
        | WorldStateDelta::axis_bit(WORLD_AXIS_JITTER)
        | WorldStateDelta::axis_bit(WORLD_AXIS_WINDOWSERVER)
        | WorldStateDelta::axis_bit(WORLD_AXIS_STALL)
        | WorldStateDelta::axis_bit(WORLD_AXIS_OOM)
        | WorldStateDelta::axis_bit(WORLD_AXIS_APOLLO_FAILURE);
    let resource_or_cost = WorldStateDelta::axis_bit(WORLD_AXIS_PRESSURE)
        | WorldStateDelta::axis_bit(WORLD_AXIS_COMPRESSOR)
        | WorldStateDelta::axis_bit(WORLD_AXIS_SWAP_RATE)
        | WorldStateDelta::axis_bit(WORLD_AXIS_REFAULT)
        | WorldStateDelta::axis_bit(WORLD_AXIS_CPU)
        | WorldStateDelta::axis_bit(WORLD_AXIS_THERMAL)
        | WorldStateDelta::axis_bit(WORLD_AXIS_THRASHING)
        | WorldStateDelta::axis_bit(WORLD_AXIS_IO_ACTIVITY)
        | WorldStateDelta::axis_bit(WORLD_AXIS_NET_RETRANSMIT)
        | WorldStateDelta::axis_bit(WORLD_AXIS_NET_DROP)
        | WorldStateDelta::axis_bit(WORLD_AXIS_GPU)
        | WorldStateDelta::axis_bit(WORLD_AXIS_ENERGY)
        | WorldStateDelta::axis_bit(WORLD_AXIS_APOLLO_COST);
    supported_axes & experience_or_stability != 0 && supported_axes & resource_or_cost != 0
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum DynamicsAuthorityPhase {
    #[default]
    Protected,
    Calibrating,
    Shadow,
    Trusted,
}

impl DynamicsAuthorityPhase {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Protected => "protected",
            Self::Calibrating => "calibrating",
            Self::Shadow => "shadow",
            Self::Trusted => "trusted",
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct DynamicsState {
    values: [f64; STATE_DIM],
    available_axes: u32,
}

impl DynamicsState {
    pub(crate) fn from_context(context: &TelemetryContextSummary) -> Self {
        let mut available_axes = 0_u32;
        let mut mark = |axis: usize, available: bool| {
            if available {
                available_axes |= WorldStateDelta::axis_bit(axis);
            }
        };
        let pressure_available = context.collector_pressure_alive;
        mark(WORLD_AXIS_PRESSURE, pressure_available);
        mark(WORLD_AXIS_FLUIDITY, context.fluidity_score.is_finite());
        mark(WORLD_AXIS_LATENCY, context.perceptual_latency_available);
        mark(WORLD_AXIS_ENERGY, context.package_watts.is_some());
        mark(WORLD_AXIS_CPU, context.cpu_core_count > 0);
        mark(WORLD_AXIS_THERMAL, context.thermal_available);
        mark(WORLD_AXIS_THRASHING, pressure_available);
        mark(WORLD_AXIS_STALL, context.stall_fraction.is_finite());
        mark(WORLD_AXIS_COMPRESSOR, pressure_available);
        mark(WORLD_AXIS_SWAP_RATE, pressure_available);
        mark(WORLD_AXIS_REFAULT, pressure_available);
        mark(WORLD_AXIS_JITTER, context.scheduler_jitter_available);
        mark(WORLD_AXIS_WINDOWSERVER, context.windowserver_cpu_available);
        mark(
            WORLD_AXIS_IO_ACTIVITY,
            context.sampled_process_io_mbps.is_some(),
        );
        mark(WORLD_AXIS_NET_RETRANSMIT, context.network_count > 0);
        mark(WORLD_AXIS_NET_DROP, context.network_count > 0);
        mark(WORLD_AXIS_GPU, context.gpu_active_residency.is_some());
        mark(WORLD_AXIS_OOM, context.signal_p_oom_30s_available);
        mark(
            WORLD_AXIS_APOLLO_COST,
            context.apollo_cycle_p95_ms.is_some(),
        );
        mark(
            WORLD_AXIS_APOLLO_FAILURE,
            context.apollo_failure_rate.is_some(),
        );
        let signed_swap =
            (context.swap_delta_bytes_per_sec / (256.0 * 1024.0 * 1024.0)).clamp(-1.0, 1.0);
        Self {
            values: [
                context.memory_pressure.clamp(0.0, 1.0),
                context.fluidity_score.clamp(0.0, 1.0),
                context.perceptual_latency_score.clamp(0.0, 1.0),
                context
                    .package_watts
                    .map_or(0.0, |watts| (watts / 50.0).clamp(0.0, 1.0)),
                context.cpu_max_busy.clamp(0.0, 1.0),
                context.thermal_score.clamp(0.0, 1.0),
                (context.thrashing_score / 50_000.0).clamp(0.0, 1.0),
                context.stall_fraction.clamp(0.0, 1.0),
                context.compressor_pressure.clamp(0.0, 1.0),
                signed_swap,
                (context.refault_delta_per_sec / 10_000.0).clamp(0.0, 1.0),
                (context.scheduler_jitter_p95_ms / 20.0).clamp(0.0, 1.0),
                context.windowserver_cpu_fraction.clamp(0.0, 1.0),
                context
                    .sampled_process_io_mbps
                    .map_or(0.0, |mbps| (mbps / 250.0).clamp(0.0, 1.0)),
                (context.network_retransmits_per_k / 100.0).clamp(0.0, 1.0),
                context.network_listen_drop_rate.clamp(0.0, 1.0),
                context.gpu_active_residency.unwrap_or(0.0).clamp(0.0, 1.0),
                context.signal_p_oom_30s.clamp(0.0, 1.0),
                context
                    .apollo_cycle_p95_ms
                    .map_or(0.0, |ms| (ms / 75.0).clamp(0.0, 1.0)),
                context.apollo_failure_rate.unwrap_or(0.0).clamp(0.0, 1.0),
            ],
            available_axes,
        }
    }

    pub(crate) fn apply(self, delta: WorldStateDelta) -> Self {
        let observed_axes = delta.observed_axes;
        let delta_values = delta_to_array(delta);
        let mut values = self.values;
        for (index, (value, change)) in values.iter_mut().zip(delta_values).enumerate() {
            if observed_axes & WorldStateDelta::axis_bit(index) != 0 && self.is_available(index) {
                let next = *value + change;
                *value = if index == WORLD_AXIS_SWAP_RATE {
                    next.clamp(-1.0, 1.0)
                } else {
                    next.clamp(0.0, 1.0)
                };
            }
        }
        Self {
            values,
            available_axes: self.available_axes,
        }
    }

    pub(crate) fn delta_from(self, baseline: Self) -> WorldStateDelta {
        let observed_axes = self.available_axes & baseline.available_axes;
        array_to_delta_with_axes(
            std::array::from_fn(|index| self.values[index] - baseline.values[index]),
            observed_axes,
        )
    }

    #[cfg(test)]
    pub(crate) fn utility(self) -> f64 {
        self.utility_on_axes(self.available_axes)
    }

    pub(crate) fn utility_on_axes(self, axes: u32) -> f64 {
        // Utility is computed only from measured axes. Missing dimensions do
        // not vote as healthy; the denominator contains only observed weight.
        const WEIGHTS: [f64; STATE_DIM] = [
            0.15, 0.15, 0.08, 0.07, 0.05, 0.07, 0.06, 0.06, 0.04, 0.035, 0.04, 0.05, 0.04, 0.025,
            0.02, 0.02, 0.025, 0.06, 0.035, 0.025,
        ];
        let mut weighted = 0.0;
        let mut weight = 0.0;
        for (index, axis_weight) in WEIGHTS.into_iter().enumerate() {
            if !self.is_available(index) || axes & WorldStateDelta::axis_bit(index) == 0 {
                continue;
            }
            let value = self.values[index];
            let health = if index == WORLD_AXIS_FLUIDITY {
                value
            } else if index == WORLD_AXIS_SWAP_RATE {
                1.0 - value.max(0.0)
            } else {
                1.0 - value
            }
            .clamp(0.0, 1.0);
            weighted += axis_weight * health;
            weight += axis_weight;
        }
        if weight <= f64::EPSILON {
            0.5
        } else {
            (weighted / weight).clamp(0.0, 1.0)
        }
    }

    fn is_available(self, index: usize) -> bool {
        index < STATE_DIM && self.available_axes & WorldStateDelta::axis_bit(index) != 0
    }

    pub(crate) fn available_axes(self) -> u32 {
        self.available_axes
    }

    pub(crate) fn axis_burden(self, index: usize) -> Option<f64> {
        if !self.is_available(index) {
            return None;
        }
        let value = self.values[index];
        Some(
            if index == WORLD_AXIS_FLUIDITY {
                1.0 - value
            } else if index == WORLD_AXIS_SWAP_RATE {
                value.max(0.0)
            } else {
                value
            }
            .clamp(0.0, 1.0),
        )
    }

    pub(crate) fn delta_from_on_axes(self, baseline: Self, axes: u32) -> WorldStateDelta {
        let observed_axes = self.available_axes & baseline.available_axes & axes;
        array_to_delta_with_axes(
            std::array::from_fn(|index| self.values[index] - baseline.values[index]),
            observed_axes,
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DynamicsEvidenceScope {
    Workload,
    Action,
    Family,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DynamicsForecast {
    pub mean_delta: WorldStateDelta,
    pub member_deltas: [WorldStateDelta; ENSEMBLE_SIZE],
    pub uncertainty: f64,
    pub effective_evidence: f64,
    pub validation_samples: u32,
    pub validation_mae: f64,
    pub validation_coverage: f64,
    /// Output dimensions backed by real observed transition evidence.
    pub supported_axes: u32,
    /// Effective real-sample support normalized to [0,1].
    pub empirical_support: f64,
    /// Empirical prediction calibration risk, separate from uncertainty.
    pub calibration_risk: f64,
    /// Current feature vector falls outside empirical training support.
    pub out_of_support: bool,
    pub scope: DynamicsEvidenceScope,
    pub ranking_eligible: bool,
    pub authoritative: bool,
    /// Present only when a C7 trusted interventional edge supports this
    /// forecast. C8 copies the ID at ranking time into ledger lineage.
    pub evidence_id: Option<EvidenceId>,
    pub model_revision: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct CausalDynamicsMetrics {
    pub phase: DynamicsAuthorityPhase,
    pub action_models: u64,
    pub ready_models: u64,
    pub ranking_eligible_models: u64,
    pub authoritative_models: u64,
    pub baseline_models: u64,
    pub baseline_ready_models: u64,
    pub gold_action_updates: u64,
    pub no_action_updates: u64,
    pub validation_samples: u64,
    pub validation_mae: f64,
    pub validation_coverage: f64,
    pub publication_revision: u64,
    pub causal_edges: u64,
    pub passive_support: u64,
    pub interventional_support: u64,
    pub contradiction_support: u64,
    pub trusted_edges: u64,
}

/// Typed support for one learned transition. Passive Gold keeps the regression
/// calibrated; only independently promoted interventional evidence can make an
/// edge trusted.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct CausalEdge {
    pub cause: String,
    pub effect: String,
    pub confidence: f64,
    pub support_count: u32,
    pub contradiction_count: u32,
    pub passive_support: u32,
    pub interventional_support: u32,
    pub contexts: Vec<String>,
    pub first_seen: i64,
    pub last_verified: i64,
    pub decay: f64,
    pub trusted: bool,
    evidence_ids: Vec<EvidenceId>,
    passive_sample_ids: Vec<u64>,
    /// Pair comparison copied on Promote. `None` on passive-only edges and
    /// on checkpoints written before this field existed (`serde default`).
    #[serde(default)]
    interventional_effect: Option<WorldStateDelta>,
    installation_id: InstallationId,
    hardware_regime: HardwareRegime,
}

impl Default for CausalEdge {
    fn default() -> Self {
        Self {
            cause: String::new(),
            effect: "world-state-delta".to_string(),
            confidence: 0.0,
            support_count: 0,
            contradiction_count: 0,
            passive_support: 0,
            interventional_support: 0,
            contexts: Vec::new(),
            first_seen: 0,
            last_verified: 0,
            decay: 1.0,
            trusted: false,
            evidence_ids: Vec::new(),
            passive_sample_ids: Vec::new(),
            interventional_effect: None,
            installation_id: InstallationId::UNKNOWN,
            hardware_regime: HardwareRegime::default(),
        }
    }
}

impl CausalEdge {
    #[allow(clippy::too_many_arguments)]
    fn observe_passive(
        &mut self,
        key: &str,
        workload: &str,
        sample_id: u64,
        quality: f64,
        timestamp_unix: i64,
        installation_id: InstallationId,
        hardware_regime: HardwareRegime,
    ) {
        let same_epoch = self.installation_id == installation_id
            && self.hardware_regime == hardware_regime
            && self.last_verified <= timestamp_unix;
        if self.installation_id.is_known() && !same_epoch {
            *self = Self::default();
        }
        if self.cause.is_empty() {
            self.cause = key.to_string();
        }
        if !self.contexts.iter().any(|context| context == workload) {
            if self.contexts.len() >= MAX_EDGE_CONTEXTS {
                self.contexts.remove(0);
            }
            self.contexts.push(workload.to_string());
        }
        if !self.passive_sample_ids.contains(&sample_id) {
            if self.passive_sample_ids.len() >= MAX_EDGE_PASSIVE_SAMPLES {
                self.passive_sample_ids.remove(0);
            }
            self.passive_sample_ids.push(sample_id);
            self.passive_support = self.passive_support.saturating_add(1);
            self.support_count = self.support_count.saturating_add(1);
        }
        self.confidence = if self.support_count == 1 {
            quality
        } else {
            (0.90 * self.confidence + 0.10 * quality).clamp(0.0, 1.0)
        };
        if self.first_seen <= 0 {
            self.first_seen = timestamp_unix;
        }
        self.last_verified = timestamp_unix;
        self.decay = 1.0;
        self.installation_id = installation_id;
        self.hardware_regime = hardware_regime;
        // Passive support never creates causal trust.
        self.trusted = self.interventional_support > 0
            && self.interventional_effect.is_some()
            && self.confidence >= MIN_INTERVENTIONAL_CONFIDENCE
            && self.contradiction_count < self.interventional_support;
    }

    fn promote(&mut self, promotion: &EvidencePromotion, now_unix: i64) -> bool {
        let sample_id = promotion.candidate.intervention().action_id();
        let observed_effect = promotion.candidate.observed_effect();
        if !self.passive_sample_ids.contains(&sample_id)
            || self.evidence_ids.contains(&promotion.evidence_id)
            || observed_effect.observed_count() == 0
        {
            return false;
        }
        if self.evidence_ids.len() >= MAX_EDGE_EVIDENCE_IDS {
            self.evidence_ids.remove(0);
        }
        self.evidence_ids.push(promotion.evidence_id);
        self.interventional_support = self.interventional_support.saturating_add(1);
        self.support_count = self.support_count.saturating_add(1);
        self.contradiction_count = self
            .contradiction_count
            .saturating_add(promotion.contradiction_count);
        let earned = promotion.effective_confidence(now_unix);
        self.confidence = (0.70 * self.confidence + 0.30 * earned).clamp(0.0, 1.0);
        self.last_verified = promotion.last_verified_unix;
        self.decay = 1.0;
        self.interventional_effect = Some(observed_effect);
        self.trusted = self.passive_support > 0
            && self.interventional_support > 0
            && self.interventional_effect.is_some()
            && self.confidence >= MIN_INTERVENTIONAL_CONFIDENCE
            && self.contradiction_count < self.interventional_support;
        true
    }

    pub(crate) fn trusted_evidence_at(&self, now_unix: i64) -> Option<EvidenceId> {
        if !self.trusted || now_unix < self.last_verified || self.last_verified <= 0 {
            return None;
        }
        let age = now_unix.saturating_sub(self.last_verified) as f64;
        let decayed = self.confidence * 0.5_f64.powf(age / MODEL_HALF_LIFE_SECS);
        (decayed >= MIN_INTERVENTIONAL_CONFIDENCE)
            .then(|| self.evidence_ids.last().copied())
            .flatten()
    }

    fn sanitize(&mut self, key: &str, installation_id: InstallationId) -> bool {
        if key.len() > MAX_MODEL_KEY_BYTES
            || self.cause.len() > MAX_MODEL_KEY_BYTES
            || self.effect.len() > 128
            || self.installation_id != installation_id
            || !self.confidence.is_finite()
            || !self.decay.is_finite()
            || self.first_seen <= 0
            || self.last_verified < self.first_seen
        {
            return false;
        }
        self.cause = key.to_string();
        self.confidence = self.confidence.clamp(0.0, 1.0);
        self.decay = self.decay.clamp(0.0, 1.0);
        self.contexts
            .retain(|context| !context.is_empty() && context.len() <= 256);
        self.contexts.truncate(MAX_EDGE_CONTEXTS);
        self.evidence_ids.retain(|id| id.0 != 0);
        self.evidence_ids.dedup();
        if self.evidence_ids.len() > MAX_EDGE_EVIDENCE_IDS {
            let start = self.evidence_ids.len() - MAX_EDGE_EVIDENCE_IDS;
            self.evidence_ids.drain(..start);
        }
        self.passive_sample_ids.retain(|id| *id != 0);
        self.passive_sample_ids.dedup();
        if self.passive_sample_ids.len() > MAX_EDGE_PASSIVE_SAMPLES {
            let start = self.passive_sample_ids.len() - MAX_EDGE_PASSIVE_SAMPLES;
            self.passive_sample_ids.drain(..start);
        }
        self.passive_support = self
            .passive_support
            .max(self.passive_sample_ids.len() as u32);
        self.interventional_support = self
            .interventional_support
            .min(self.evidence_ids.len() as u32);
        self.support_count = self
            .passive_support
            .saturating_add(self.interventional_support);
        if let Some(effect) = self.interventional_effect {
            if effect.is_finite() && effect.observed_count() > 0 {
                self.interventional_effect = Some(effect.clamped(-1.0, 1.0));
            } else {
                self.interventional_effect = None;
            }
        }
        self.trusted = self.passive_support > 0
            && self.interventional_support > 0
            && self.interventional_effect.is_some()
            && self.confidence >= MIN_INTERVENTIONAL_CONFIDENCE
            && self.contradiction_count < self.interventional_support;
        true
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
struct EnsembleMember {
    #[serde(
        default = "default_weights",
        serialize_with = "serialize_state_weights",
        deserialize_with = "deserialize_state_weights"
    )]
    weights: [[f64; FEATURE_DIM]; STATE_DIM],
    updates: u32,
}

fn default_weights() -> [[f64; FEATURE_DIM]; STATE_DIM] {
    [[0.0; FEATURE_DIM]; STATE_DIM]
}

fn serialize_state_weights<S>(
    weights: &[[f64; FEATURE_DIM]; STATE_DIM],
    serializer: S,
) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    let rows: Vec<Vec<f64>> = weights.iter().map(|row| row.to_vec()).collect();
    rows.serialize(serializer)
}

fn default_feature_vector() -> [f64; FEATURE_DIM] {
    [0.0; FEATURE_DIM]
}

fn serialize_feature_vector<S>(
    values: &[f64; FEATURE_DIM],
    serializer: S,
) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    values.as_slice().serialize(serializer)
}

fn deserialize_feature_vector<'de, D>(deserializer: D) -> Result<[f64; FEATURE_DIM], D::Error>
where
    D: Deserializer<'de>,
{
    let values = Vec::<f64>::deserialize(deserializer)?;
    if values.len() != FEATURE_DIM {
        return Err(serde::de::Error::custom(format!(
            "expected {FEATURE_DIM} feature-envelope values, got {}",
            values.len()
        )));
    }
    let mut out = [0.0; FEATURE_DIM];
    out.copy_from_slice(&values);
    Ok(out)
}

fn deserialize_state_weights<'de, D>(
    deserializer: D,
) -> Result<[[f64; FEATURE_DIM]; STATE_DIM], D::Error>
where
    D: Deserializer<'de>,
{
    let rows = Vec::<Vec<f64>>::deserialize(deserializer)?;
    if !matches!(rows.len(), LEGACY_STATE_DIM | V1_STATE_DIM | STATE_DIM) {
        return Err(serde::de::Error::custom(format!(
            "expected {LEGACY_STATE_DIM}, {V1_STATE_DIM} or {STATE_DIM} state rows, got {}",
            rows.len()
        )));
    }
    let mut weights = default_weights();
    let legacy = rows.len() == LEGACY_STATE_DIM;
    for (output, row) in rows.into_iter().enumerate() {
        if !matches!(row.len(), LEGACY_FEATURE_DIM | V1_FEATURE_DIM | FEATURE_DIM) {
            return Err(serde::de::Error::custom(format!(
                "expected {LEGACY_FEATURE_DIM}, {V1_FEATURE_DIM} or {FEATURE_DIM} features in state row, got {}",
                row.len()
            )));
        }
        // Latency was inserted after fluidity. Preserve all historical output
        // meanings and initialize the new latency row/feature at zero.
        let migrated_output = if legacy && output >= 2 {
            output + 1
        } else {
            output
        };
        weights[migrated_output][..row.len()].copy_from_slice(&row);
    }
    Ok(weights)
}

fn default_state_variance() -> [f64; STATE_DIM] {
    [0.0; STATE_DIM]
}

fn deserialize_state_variance<'de, D>(deserializer: D) -> Result<[f64; STATE_DIM], D::Error>
where
    D: Deserializer<'de>,
{
    let values = Vec::<f64>::deserialize(deserializer)?;
    if !matches!(values.len(), LEGACY_STATE_DIM | V1_STATE_DIM | STATE_DIM) {
        return Err(serde::de::Error::custom(format!(
            "expected {LEGACY_STATE_DIM}, {V1_STATE_DIM} or {STATE_DIM} state variances, got {}",
            values.len()
        )));
    }
    let mut migrated = default_state_variance();
    if values.len() == LEGACY_STATE_DIM {
        migrated[..2].copy_from_slice(&values[..2]);
        migrated[3..(3 + LEGACY_STATE_DIM - 2)].copy_from_slice(&values[2..]);
    } else {
        migrated[..values.len()].copy_from_slice(&values);
    }
    Ok(migrated)
}

impl Default for EnsembleMember {
    fn default() -> Self {
        Self {
            weights: [[0.0; FEATURE_DIM]; STATE_DIM],
            updates: 0,
        }
    }
}

impl EnsembleMember {
    fn predict(&self, features: &[f64; FEATURE_DIM]) -> [f64; STATE_DIM] {
        std::array::from_fn(|output| {
            self.weights[output]
                .iter()
                .zip(features)
                .map(|(weight, feature)| weight * feature)
                .sum::<f64>()
                .clamp(-1.0, 1.0)
        })
    }

    fn update(
        &mut self,
        features: &[f64; FEATURE_DIM],
        target: &[f64; STATE_DIM],
        observed_axes: u32,
        bootstrap_weight: f64,
    ) {
        let prediction = self.predict(features);
        let norm = features.iter().map(|value| value * value).sum::<f64>() + 0.25;
        let anneal = 1.0 / (1.0 + self.updates as f64 / 256.0).sqrt();
        let step = (0.16 * anneal * bootstrap_weight / norm).clamp(0.002, 0.20);
        for output in 0..STATE_DIM {
            if observed_axes & WorldStateDelta::axis_bit(output) == 0 {
                continue;
            }
            let error = (target[output] - prediction[output]).clamp(-1.0, 1.0);
            for (weight, feature) in self.weights[output].iter_mut().zip(features) {
                *weight = (*weight + step * error * feature).clamp(-2.0, 2.0);
            }
        }
        self.updates = self.updates.saturating_add(1);
    }

    fn sanitize(&mut self) -> bool {
        if self
            .weights
            .iter()
            .flatten()
            .any(|weight| !weight.is_finite())
        {
            return false;
        }
        for weight in self.weights.iter_mut().flatten() {
            *weight = weight.clamp(-2.0, 2.0);
        }
        true
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
struct DynamicsRegressor {
    observations: u32,
    evidence_mass: f64,
    quality_ema: f64,
    validation_samples: u32,
    validation_mae_ema: f64,
    validation_coverage_ema: f64,
    /// Effective real-transition support per output. Legacy checkpoints omit
    /// this field and therefore restore with no output authority.
    output_evidence_mass: [f64; STATE_DIM],
    output_validation_samples: [u32; STATE_DIM],
    output_validation_mae_ema: [f64; STATE_DIM],
    output_validation_coverage_ema: [f64; STATE_DIM],
    #[serde(
        default = "default_state_variance",
        deserialize_with = "deserialize_state_variance"
    )]
    residual_variance_ema: [f64; STATE_DIM],
    /// Empirical feature envelope. A v1 checkpoint has no envelope and stays
    /// shadow-only until fresh v2 observations establish one.
    #[serde(
        default = "default_feature_vector",
        serialize_with = "serialize_feature_vector",
        deserialize_with = "deserialize_feature_vector"
    )]
    feature_min: [f64; FEATURE_DIM],
    #[serde(
        default = "default_feature_vector",
        serialize_with = "serialize_feature_vector",
        deserialize_with = "deserialize_feature_vector"
    )]
    feature_max: [f64; FEATURE_DIM],
    feature_support_samples: u32,
    mean_horizon_cycles: f64,
    last_observed_unix: i64,
    hardware_regime: HardwareRegime,
    installation_id: InstallationId,
    members: [EnsembleMember; ENSEMBLE_SIZE],
}

impl Default for DynamicsRegressor {
    fn default() -> Self {
        Self {
            observations: 0,
            evidence_mass: 0.0,
            quality_ema: 0.0,
            validation_samples: 0,
            validation_mae_ema: 0.0,
            validation_coverage_ema: 0.0,
            output_evidence_mass: [0.0; STATE_DIM],
            output_validation_samples: [0; STATE_DIM],
            output_validation_mae_ema: [0.0; STATE_DIM],
            output_validation_coverage_ema: [0.0; STATE_DIM],
            residual_variance_ema: [0.0; STATE_DIM],
            feature_min: [0.0; FEATURE_DIM],
            feature_max: [0.0; FEATURE_DIM],
            feature_support_samples: 0,
            mean_horizon_cycles: 1.0,
            last_observed_unix: 0,
            hardware_regime: HardwareRegime::default(),
            installation_id: InstallationId::UNKNOWN,
            members: std::array::from_fn(|_| EnsembleMember::default()),
        }
    }
}

impl DynamicsRegressor {
    #[allow(clippy::too_many_arguments)]
    fn observe(
        &mut self,
        features: &[f64; FEATURE_DIM],
        target: WorldStateDelta,
        horizon_cycles: u64,
        quality: f64,
        timestamp_unix: i64,
        hardware_regime: HardwareRegime,
        installation_id: InstallationId,
        sample_id: u64,
    ) {
        let same_epoch = self.installation_id.is_known()
            && self.installation_id == installation_id
            && self.hardware_regime.is_known()
            && self.hardware_regime == hardware_regime
            && timestamp_unix >= self.last_observed_unix;
        if !same_epoch {
            *self = Self::default();
        }

        let target_delta = target.clamped(-1.0, 1.0);
        let observed_axes = target_delta.observed_axes;
        let target = delta_to_array(target_delta);
        if self.observations >= 4 {
            let prediction = self.predict_arrays(features);
            let mut mae = 0.0;
            let mut covered = 0_u32;
            let mut measured = 0_u32;
            for (output, target_value) in target.iter().copied().enumerate() {
                if observed_axes & WorldStateDelta::axis_bit(output) == 0 {
                    continue;
                }
                let error = (target_value - prediction.mean[output]).abs();
                mae += error;
                let radius = 2.0
                    * (prediction.variance[output] + self.residual_variance_ema[output] + 1e-5)
                        .sqrt();
                covered = covered.saturating_add(u32::from(error <= radius.max(0.01)));
                measured = measured.saturating_add(1);
                self.residual_variance_ema[output] = (0.90 * self.residual_variance_ema[output]
                    + 0.10 * error * error)
                    .clamp(0.0, 1.0);
                let axis_samples = self.output_validation_samples[output];
                self.output_validation_mae_ema[output] = if axis_samples == 0 {
                    error
                } else {
                    0.90 * self.output_validation_mae_ema[output] + 0.10 * error
                };
                let axis_covered = if error <= radius.max(0.01) { 1.0 } else { 0.0 };
                self.output_validation_coverage_ema[output] = if axis_samples == 0 {
                    axis_covered
                } else {
                    0.90 * self.output_validation_coverage_ema[output] + 0.10 * axis_covered
                };
                self.output_validation_samples[output] = axis_samples.saturating_add(1);
            }
            if measured > 0 {
                mae /= f64::from(measured);
                let coverage = f64::from(covered) / f64::from(measured);
                if self.validation_samples == 0 {
                    self.validation_mae_ema = mae;
                    self.validation_coverage_ema = coverage;
                } else {
                    self.validation_mae_ema = 0.90 * self.validation_mae_ema + 0.10 * mae;
                    self.validation_coverage_ema =
                        0.90 * self.validation_coverage_ema + 0.10 * coverage;
                }
                self.validation_samples = self.validation_samples.saturating_add(1);
            }
        }

        for (index, member) in self.members.iter_mut().enumerate() {
            member.update(
                features,
                &target,
                observed_axes,
                bootstrap_weight(sample_id, index as u64),
            );
        }
        for output in 0..STATE_DIM {
            if observed_axes & WorldStateDelta::axis_bit(output) != 0 {
                self.output_evidence_mass[output] =
                    (self.output_evidence_mass[output] + 1.0).min(EVIDENCE_CAP);
            }
        }
        if self.feature_support_samples == 0 {
            self.feature_min = *features;
            self.feature_max = *features;
        } else {
            for (index, value) in features.iter().copied().enumerate() {
                self.feature_min[index] = self.feature_min[index].min(value);
                self.feature_max[index] = self.feature_max[index].max(value);
            }
        }
        self.feature_support_samples = self.feature_support_samples.saturating_add(1);
        self.observations = self.observations.saturating_add(1);
        self.evidence_mass =
            (if same_epoch { self.evidence_mass } else { 0.0 } + 1.0).min(EVIDENCE_CAP);
        self.quality_ema = if self.observations == 1 {
            quality
        } else {
            0.90 * self.quality_ema + 0.10 * quality
        }
        .clamp(0.0, 1.0);
        self.mean_horizon_cycles = if self.observations == 1 {
            horizon_cycles.max(1) as f64
        } else {
            0.90 * self.mean_horizon_cycles + 0.10 * horizon_cycles.max(1) as f64
        };
        self.last_observed_unix = timestamp_unix;
        self.hardware_regime = hardware_regime;
        self.installation_id = installation_id;
    }

    fn effective_evidence_at(&self, now_unix: i64) -> f64 {
        if self.last_observed_unix <= 0 || now_unix < self.last_observed_unix {
            return 0.0;
        }
        let age = (now_unix - self.last_observed_unix) as f64;
        (self.evidence_mass * 0.5_f64.powf(age / MODEL_HALF_LIFE_SECS)).clamp(0.0, EVIDENCE_CAP)
    }

    fn output_effective_evidence_at(&self, output: usize, now_unix: i64) -> f64 {
        if output >= STATE_DIM || self.last_observed_unix <= 0 || now_unix < self.last_observed_unix
        {
            return 0.0;
        }
        let age = (now_unix - self.last_observed_unix) as f64;
        (self.output_evidence_mass[output] * 0.5_f64.powf(age / MODEL_HALF_LIFE_SECS))
            .clamp(0.0, EVIDENCE_CAP)
    }

    fn supported_axes_at(&self, now_unix: i64) -> u32 {
        let mut axes = 0_u32;
        for output in 0..STATE_DIM {
            if self.output_effective_evidence_at(output, now_unix) >= MIN_PREDICTION_EVIDENCE {
                axes |= WorldStateDelta::axis_bit(output);
            }
        }
        axes
    }

    fn features_out_of_support(&self, features: &[f64; FEATURE_DIM]) -> bool {
        if self.feature_support_samples < 4 {
            return true;
        }
        features.iter().enumerate().any(|(index, value)| {
            let min = self.feature_min[index];
            let max = self.feature_max[index];
            let span = (max - min).abs();
            let margin = (span * 0.20).max(0.10);
            *value < min - margin || *value > max + margin
        })
    }

    fn ready_for(
        &self,
        context: &TelemetryContextSummary,
        installation_id: InstallationId,
    ) -> bool {
        installation_id.is_known()
            && self.installation_id == installation_id
            && self.hardware_regime.matches_context(context)
            && self.quality_ema >= MIN_PREDICTION_QUALITY
            && self.effective_evidence_at(context.timestamp_unix) >= MIN_PREDICTION_EVIDENCE
    }

    fn forecast(
        &self,
        features: &[f64; FEATURE_DIM],
        context: &TelemetryContextSummary,
        installation_id: InstallationId,
        scope: DynamicsEvidenceScope,
    ) -> Option<DynamicsForecast> {
        if !self.ready_for(context, installation_id) {
            return None;
        }
        let prediction = self.predict_arrays(features);
        let evidence = self.effective_evidence_at(context.timestamp_unix).max(1.0);
        let supported_axes = self.supported_axes_at(context.timestamp_unix);
        let supported_count = supported_axes.count_ones();
        if supported_count == 0 {
            return None;
        }
        let mut ensemble_variance = 0.0;
        let mut residual_variance = 0.0;
        let mut support_sum = 0.0;
        let mut calibration_mae = 0.0;
        let mut calibration_coverage = 0.0;
        let mut calibration_count = 0_u32;
        for output in 0..STATE_DIM {
            if supported_axes & WorldStateDelta::axis_bit(output) == 0 {
                continue;
            }
            ensemble_variance += prediction.variance[output];
            residual_variance += self.residual_variance_ema[output];
            support_sum += self.output_effective_evidence_at(output, context.timestamp_unix);
            if self.output_validation_samples[output] > 0 {
                calibration_mae += self.output_validation_mae_ema[output];
                calibration_coverage += self.output_validation_coverage_ema[output];
                calibration_count = calibration_count.saturating_add(1);
            }
        }
        ensemble_variance /= f64::from(supported_count);
        residual_variance /= f64::from(supported_count);
        let empirical_support =
            (support_sum / f64::from(supported_count) / MIN_AUTHORITATIVE_EVIDENCE).clamp(0.0, 1.0);
        let (calibration_mae, calibration_coverage) = if calibration_count == 0 {
            (1.0, 0.0)
        } else {
            (
                calibration_mae / f64::from(calibration_count),
                calibration_coverage / f64::from(calibration_count),
            )
        };
        let calibration_risk = (0.55 * (calibration_mae / MAX_RANKING_MAE).clamp(0.0, 1.0)
            + 0.45 * (1.0 - calibration_coverage).clamp(0.0, 1.0))
        .clamp(0.0, 1.0);
        let out_of_support = self.features_out_of_support(features);
        let systemic_support = systemic_support_eligible(supported_axes);
        let cold_start = 0.01 / evidence.sqrt();
        let uncertainty = (ensemble_variance + residual_variance).sqrt() + cold_start;
        let uncertainty = uncertainty.clamp(0.0, 1.0);
        let ranking_eligible = !out_of_support
            && systemic_support
            && evidence >= MIN_RANKING_EVIDENCE
            && self.validation_samples >= MIN_RANKING_VALIDATIONS
            && self.quality_ema >= MIN_AUTHORITATIVE_QUALITY
            && self.validation_mae_ema <= MAX_RANKING_MAE
            && self.validation_coverage_ema >= MIN_RANKING_COVERAGE
            && uncertainty <= MAX_RANKING_UNCERTAINTY
            && calibration_risk <= 0.65;
        let authoritative = scope != DynamicsEvidenceScope::Family
            && ranking_eligible
            && evidence >= MIN_AUTHORITATIVE_EVIDENCE
            && self.validation_samples >= MIN_AUTHORITATIVE_VALIDATIONS
            && self.quality_ema >= MIN_AUTHORITATIVE_QUALITY
            && self.validation_mae_ema <= MAX_AUTHORITATIVE_MAE
            && self.validation_coverage_ema >= MIN_AUTHORITATIVE_COVERAGE
            && uncertainty <= MAX_AUTHORITATIVE_UNCERTAINTY
            && calibration_risk <= 0.40;
        Some(DynamicsForecast {
            mean_delta: array_to_delta_with_axes(prediction.mean, supported_axes)
                .clamped(-1.0, 1.0),
            member_deltas: prediction
                .members
                .map(|member| array_to_delta_with_axes(member, supported_axes)),
            uncertainty,
            effective_evidence: evidence,
            validation_samples: self.validation_samples,
            validation_mae: self.validation_mae_ema,
            validation_coverage: self.validation_coverage_ema,
            supported_axes,
            empirical_support,
            calibration_risk,
            out_of_support,
            scope,
            ranking_eligible,
            authoritative,
            evidence_id: None,
            model_revision: 0,
        })
    }

    fn predict_arrays(&self, features: &[f64; FEATURE_DIM]) -> EnsembleArrays {
        let members = self
            .members
            .each_ref()
            .map(|member| member.predict(features));
        let mean = std::array::from_fn(|output| {
            members.iter().map(|member| member[output]).sum::<f64>() / ENSEMBLE_SIZE as f64
        });
        let variance = std::array::from_fn(|output| {
            members
                .iter()
                .map(|member| {
                    let residual = member[output] - mean[output];
                    residual * residual
                })
                .sum::<f64>()
                / ENSEMBLE_SIZE as f64
        });
        EnsembleArrays {
            mean,
            variance,
            members,
        }
    }

    fn sanitize(&mut self) -> bool {
        if !self.evidence_mass.is_finite()
            || !self.quality_ema.is_finite()
            || !self.validation_mae_ema.is_finite()
            || !self.validation_coverage_ema.is_finite()
            || !self.mean_horizon_cycles.is_finite()
            || self
                .residual_variance_ema
                .iter()
                .any(|value| !value.is_finite())
            || self
                .output_evidence_mass
                .iter()
                .any(|value| !value.is_finite())
            || self
                .output_validation_mae_ema
                .iter()
                .any(|value| !value.is_finite())
            || self
                .output_validation_coverage_ema
                .iter()
                .any(|value| !value.is_finite())
            || self.feature_min.iter().any(|value| !value.is_finite())
            || self.feature_max.iter().any(|value| !value.is_finite())
            || self.members.iter_mut().any(|member| !member.sanitize())
        {
            return false;
        }
        self.evidence_mass = self.evidence_mass.clamp(0.0, EVIDENCE_CAP);
        self.quality_ema = self.quality_ema.clamp(0.0, 1.0);
        self.validation_mae_ema = self.validation_mae_ema.clamp(0.0, 1.0);
        self.validation_coverage_ema = self.validation_coverage_ema.clamp(0.0, 1.0);
        self.mean_horizon_cycles = self.mean_horizon_cycles.clamp(1.0, 600.0);
        for variance in &mut self.residual_variance_ema {
            *variance = variance.clamp(0.0, 1.0);
        }
        for value in &mut self.output_evidence_mass {
            *value = value.clamp(0.0, EVIDENCE_CAP);
        }
        for value in &mut self.output_validation_mae_ema {
            *value = value.clamp(0.0, 1.0);
        }
        for value in &mut self.output_validation_coverage_ema {
            *value = value.clamp(0.0, 1.0);
        }
        true
    }

    fn reset_legacy_authority(&mut self) {
        self.observations = 0;
        self.evidence_mass = 0.0;
        self.quality_ema = 0.0;
        self.validation_samples = 0;
        self.validation_mae_ema = 0.0;
        self.validation_coverage_ema = 0.0;
        self.output_evidence_mass = [0.0; STATE_DIM];
        self.output_validation_samples = [0; STATE_DIM];
        self.output_validation_mae_ema = [0.0; STATE_DIM];
        self.output_validation_coverage_ema = [0.0; STATE_DIM];
        self.residual_variance_ema = [0.0; STATE_DIM];
        self.feature_min = [0.0; FEATURE_DIM];
        self.feature_max = [0.0; FEATURE_DIM];
        self.feature_support_samples = 0;
    }
}

struct EnsembleArrays {
    mean: [f64; STATE_DIM],
    variance: [f64; STATE_DIM],
    members: [[f64; STATE_DIM]; ENSEMBLE_SIZE],
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct CausalDynamicsModel {
    schema_version: u32,
    installation_id: InstallationId,
    action_models: BTreeMap<String, DynamicsRegressor>,
    baseline_models: BTreeMap<String, DynamicsRegressor>,
    causal_edges: BTreeMap<String, CausalEdge>,
    revision: u64,
    gold_action_updates: u64,
    no_action_updates: u64,
}

impl Default for CausalDynamicsModel {
    fn default() -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            installation_id: InstallationId::UNKNOWN,
            action_models: BTreeMap::new(),
            baseline_models: BTreeMap::new(),
            causal_edges: BTreeMap::new(),
            revision: 0,
            gold_action_updates: 0,
            no_action_updates: 0,
        }
    }
}

impl CausalDynamicsModel {
    pub fn new(installation_id: InstallationId) -> Self {
        Self {
            installation_id,
            ..Self::default()
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn observe_action(
        &mut self,
        action_key: &str,
        family: &str,
        workload: &str,
        before: &TelemetryContextSummary,
        target: WorldStateDelta,
        horizon_cycles: u64,
        quality: f64,
        timestamp_unix: i64,
        hardware_regime: HardwareRegime,
        installation_id: InstallationId,
        sample_id: u64,
    ) {
        if !observation_valid(
            before,
            target,
            quality,
            timestamp_unix,
            hardware_regime,
            installation_id,
        ) || action_key.chars().count() > 320
            || workload.chars().count() > 64
            || family.chars().count() > 64
        {
            return;
        }
        self.ensure_origin(installation_id);
        let features = encode(before, DynamicsState::from_context(before));
        let keys = [
            action_key.to_string(),
            format!("{workload}|{action_key}"),
            format!("{family}:*"),
        ];
        for key in keys {
            evict_if_full(&mut self.action_models, MAX_ACTION_MODELS, &key);
            self.action_models.entry(key.clone()).or_default().observe(
                &features,
                target,
                horizon_cycles,
                quality,
                timestamp_unix,
                hardware_regime,
                installation_id,
                sample_id,
            );
            evict_edge_if_full(&mut self.causal_edges, &key);
            self.causal_edges
                .entry(key.clone())
                .or_default()
                .observe_passive(
                    &key,
                    workload,
                    sample_id,
                    quality,
                    timestamp_unix,
                    installation_id,
                    hardware_regime,
                );
        }
        self.gold_action_updates = self.gold_action_updates.saturating_add(1);
        self.revision = self.revision.wrapping_add(1);
    }

    pub fn observe_no_action(
        &mut self,
        before: &TelemetryContextSummary,
        after: &TelemetryContextSummary,
        quality: f64,
        installation_id: InstallationId,
    ) {
        let cycle_gap = after.cycle.saturating_sub(before.cycle);
        if cycle_gap == 0
            || cycle_gap > 120
            || before.workload != after.workload
            || after.timestamp_unix < before.timestamp_unix
            || after.timestamp_unix.saturating_sub(before.timestamp_unix) > 120
        {
            return;
        }
        let hardware = HardwareRegime::from_context(after);
        let target = WorldStateDelta::between(before, after)
            .scaled(1.0 / cycle_gap as f64)
            .clamped(-0.05, 0.05);
        if !observation_valid(
            before,
            target,
            quality,
            after.timestamp_unix,
            hardware,
            installation_id,
        ) {
            return;
        }
        self.ensure_origin(installation_id);
        let features = encode(before, DynamicsState::from_context(before));
        for key in ["any".to_string(), after.workload.clone()] {
            evict_if_full(&mut self.baseline_models, MAX_BASELINE_MODELS, &key);
            self.baseline_models.entry(key).or_default().observe(
                &features,
                target,
                1,
                quality,
                after.timestamp_unix,
                hardware,
                installation_id,
                after.cycle,
            );
        }
        self.no_action_updates = self.no_action_updates.saturating_add(1);
        self.revision = self.revision.wrapping_add(1);
    }

    pub fn predict_action(
        &self,
        action_key: &str,
        workload: &str,
        context: &TelemetryContextSummary,
        installation_id: InstallationId,
    ) -> Option<DynamicsForecast> {
        self.predict_action_from_state(
            action_key,
            workload,
            context,
            DynamicsState::from_context(context),
            installation_id,
        )
    }

    pub(crate) fn predict_action_from_state(
        &self,
        action_key: &str,
        workload: &str,
        context: &TelemetryContextSummary,
        state: DynamicsState,
        installation_id: InstallationId,
    ) -> Option<DynamicsForecast> {
        if self.installation_id != installation_id || !installation_id.is_known() {
            return None;
        }
        let features = encode(context, state);
        let workload_key = format!("{workload}|{action_key}");
        let family_key = action_key
            .split_once(':')
            .map(|(family, _)| format!("{family}:*"));
        for (key, scope) in [
            (Some(workload_key.as_str()), DynamicsEvidenceScope::Workload),
            (Some(action_key), DynamicsEvidenceScope::Action),
            (family_key.as_deref(), DynamicsEvidenceScope::Family),
        ] {
            let Some(model) = key.and_then(|key| self.action_models.get(key)) else {
                continue;
            };
            if let Some(mut forecast) = model.forecast(&features, context, installation_id, scope) {
                if let Some(edge) = key.and_then(|key| self.causal_edges.get(key)) {
                    if let Some(evidence_id) = edge.trusted_evidence_at(context.timestamp_unix) {
                        forecast.evidence_id = Some(evidence_id);
                        forecast.model_revision = self.publication_revision();
                        if let Some(effect) = edge.interventional_effect {
                            forecast.mean_delta = effect.clamped(-1.0, 1.0);
                        }
                    }
                }
                return Some(forecast);
            }
        }
        None
    }

    pub(crate) fn predict_baseline_from_state(
        &self,
        workload: &str,
        context: &TelemetryContextSummary,
        state: DynamicsState,
        installation_id: InstallationId,
    ) -> Option<DynamicsForecast> {
        if self.installation_id != installation_id || !installation_id.is_known() {
            return None;
        }
        let features = encode(context, state);
        for key in [workload, "any"] {
            let Some(model) = self.baseline_models.get(key) else {
                continue;
            };
            if let Some(forecast) = model.forecast(
                &features,
                context,
                installation_id,
                DynamicsEvidenceScope::Workload,
            ) {
                return Some(forecast);
            }
        }
        None
    }

    pub fn publication_revision(&self) -> u64 {
        self.revision.saturating_add(PUBLICATION_CADENCE - 1) / PUBLICATION_CADENCE
    }

    /// C7: attach a Survival-promoted intervention to the exact passive sample
    /// that trained this model. No state transition is replayed or fabricated.
    pub fn promote_interventional(&mut self, promotion: &EvidencePromotion, now_unix: i64) -> bool {
        let candidate = &promotion.candidate;
        let sample_id = candidate.intervention().action_id();
        let provenance = candidate.intervention().context().provenance;
        if !self.installation_id.is_known()
            || sample_id == 0
            || now_unix <= 0
            || provenance != EvidenceProvenance::ObservedLocal
            || matches!(
                candidate.intervention().attribution_confidence(),
                AttributionConfidence::Unknown
            )
            || promotion.effective_confidence(now_unix) < MIN_INTERVENTIONAL_CONFIDENCE
        {
            return false;
        }
        let Some(exact_key) = self.exact_action_key_for_sample(sample_id) else {
            return false;
        };
        let family = exact_key
            .split_once(':')
            .map_or_else(|| exact_key.clone(), |(family, _)| format!("{family}:*"));
        let workload_keys: Vec<String> = self
            .causal_edges
            .get(&exact_key)
            .map(|edge| {
                edge.contexts
                    .iter()
                    .map(|workload| format!("{workload}|{exact_key}"))
                    .collect()
            })
            .unwrap_or_default();
        let mut keys = vec![exact_key, family];
        keys.extend(workload_keys);

        let mut updated = false;
        for key in keys {
            if let Some(edge) = self.causal_edges.get_mut(&key) {
                updated |= edge.promote(promotion, now_unix);
            }
        }
        if updated {
            // Trust changes must reach consumers even if no more passive
            // observations arrive. Ordinary sample updates remain batched.
            self.revision = self
                .publication_revision()
                .saturating_mul(PUBLICATION_CADENCE)
                .saturating_add(1);
        }
        updated
    }

    fn exact_action_key_for_sample(&self, sample_id: u64) -> Option<String> {
        self.causal_edges.iter().find_map(|(key, edge)| {
            let exact = !key.contains('|') && !key.ends_with(":*");
            (exact && edge.passive_sample_ids.contains(&sample_id)).then(|| key.clone())
        })
    }

    pub fn causal_edge(&self, key: &str) -> Option<&CausalEdge> {
        self.causal_edges.get(key)
    }

    pub fn trusted_evidence_for_action(
        &self,
        action_key: &str,
        workload: &str,
        now_unix: i64,
    ) -> Option<EvidenceId> {
        let workload_key = format!("{workload}|{action_key}");
        let family_key = action_key
            .split_once(':')
            .map(|(family, _)| format!("{family}:*"));
        for key in [
            Some(workload_key.as_str()),
            Some(action_key),
            family_key.as_deref(),
        ] {
            if let Some(evidence) = key
                .and_then(|key| self.causal_edges.get(key))
                .and_then(|edge| edge.trusted_evidence_at(now_unix))
            {
                return Some(evidence);
            }
        }
        None
    }

    pub fn metrics(&self, context: Option<&TelemetryContextSummary>) -> CausalDynamicsMetrics {
        let mut metrics = CausalDynamicsMetrics {
            action_models: self.action_models.len() as u64,
            baseline_models: self.baseline_models.len() as u64,
            causal_edges: self.causal_edges.len() as u64,
            gold_action_updates: self.gold_action_updates,
            no_action_updates: self.no_action_updates,
            publication_revision: self.publication_revision(),
            ..CausalDynamicsMetrics::default()
        };
        for edge in self.causal_edges.values() {
            metrics.passive_support = metrics
                .passive_support
                .saturating_add(u64::from(edge.passive_support));
            metrics.interventional_support = metrics
                .interventional_support
                .saturating_add(u64::from(edge.interventional_support));
            metrics.contradiction_support = metrics
                .contradiction_support
                .saturating_add(u64::from(edge.contradiction_count));
            metrics.trusted_edges = metrics
                .trusted_edges
                .saturating_add(u64::from(edge.trusted));
        }
        let Some(context) = context else {
            metrics.phase = if self.action_models.is_empty() {
                DynamicsAuthorityPhase::Protected
            } else {
                DynamicsAuthorityPhase::Calibrating
            };
            return metrics;
        };
        let mut weighted_mae = 0.0;
        let mut weighted_coverage = 0.0;
        for (key, model) in &self.action_models {
            metrics.validation_samples = metrics
                .validation_samples
                .saturating_add(model.validation_samples as u64);
            weighted_mae += model.validation_mae_ema * model.validation_samples as f64;
            weighted_coverage += model.validation_coverage_ema * model.validation_samples as f64;
            if model.ready_for(context, self.installation_id) {
                metrics.ready_models = metrics.ready_models.saturating_add(1);
                let features = encode(context, DynamicsState::from_context(context));
                let scope = if key.ends_with(":*") {
                    DynamicsEvidenceScope::Family
                } else if key.contains('|') {
                    DynamicsEvidenceScope::Workload
                } else {
                    DynamicsEvidenceScope::Action
                };
                if let Some(forecast) =
                    model.forecast(&features, context, self.installation_id, scope)
                {
                    if forecast.ranking_eligible {
                        metrics.ranking_eligible_models =
                            metrics.ranking_eligible_models.saturating_add(1);
                    }
                    if forecast.authoritative {
                        metrics.authoritative_models =
                            metrics.authoritative_models.saturating_add(1);
                    }
                }
            }
        }
        metrics.baseline_ready_models = self
            .baseline_models
            .values()
            .filter(|model| model.ready_for(context, self.installation_id))
            .count() as u64;
        if metrics.validation_samples > 0 {
            metrics.validation_mae = weighted_mae / metrics.validation_samples as f64;
            metrics.validation_coverage = weighted_coverage / metrics.validation_samples as f64;
        }
        metrics.phase = if self.action_models.is_empty() {
            DynamicsAuthorityPhase::Protected
        } else if metrics.ready_models == 0 {
            DynamicsAuthorityPhase::Calibrating
        } else if metrics.authoritative_models == 0 {
            DynamicsAuthorityPhase::Shadow
        } else {
            DynamicsAuthorityPhase::Trusted
        };
        metrics
    }

    pub fn sanitized_for_restore(
        mut self,
        installation_id: InstallationId,
        same_origin: bool,
    ) -> Self {
        let legacy_schema = self.schema_version == 1;
        if !same_origin
            || !matches!(self.schema_version, 1 | SCHEMA_VERSION)
            || !installation_id.is_known()
            || self.installation_id != installation_id
        {
            return Self::new(installation_id);
        }
        if legacy_schema {
            // v1 persisted weights but had no per-axis availability/support.
            // Keep those weights only as shadow priors; all authority must be
            // re-earned from fresh v2 observed transitions.
            for model in self
                .action_models
                .values_mut()
                .chain(self.baseline_models.values_mut())
            {
                model.reset_legacy_authority();
            }
            for edge in self.causal_edges.values_mut() {
                edge.trusted = false;
                edge.interventional_effect = None;
            }
        }
        self.action_models.retain(|key, model| {
            key.len() <= MAX_MODEL_KEY_BYTES
                && model.installation_id == installation_id
                && model.sanitize()
        });
        self.baseline_models.retain(|key, model| {
            key.len() <= MAX_WORKLOAD_KEY_BYTES
                && model.installation_id == installation_id
                && model.sanitize()
        });
        self.causal_edges
            .retain(|key, edge| edge.sanitize(key, installation_id));
        while self.action_models.len() > MAX_ACTION_MODELS {
            evict_weakest(&mut self.action_models);
        }
        while self.baseline_models.len() > MAX_BASELINE_MODELS {
            evict_weakest(&mut self.baseline_models);
        }
        while self.causal_edges.len() > MAX_CAUSAL_EDGES {
            let Some(key) = self.causal_edges.keys().next().cloned() else {
                break;
            };
            self.causal_edges.remove(&key);
        }
        self.schema_version = SCHEMA_VERSION;
        self.installation_id = installation_id;
        self
    }

    fn ensure_origin(&mut self, installation_id: InstallationId) {
        if self.installation_id != installation_id {
            *self = Self::new(installation_id);
        }
    }
}

fn encode(context: &TelemetryContextSummary, state: DynamicsState) -> [f64; FEATURE_DIM] {
    let centered = |axis: usize| {
        if !state.is_available(axis) {
            0.0
        } else if axis == WORLD_AXIS_SWAP_RATE {
            state.values[axis]
        } else {
            state.values[axis] * 2.0 - 1.0
        }
    };
    let mut features = [0.0; FEATURE_DIM];
    // Keep the v1 columns stable for checkpoint migration.
    features[0] = 1.0;
    features[1] = centered(WORLD_AXIS_PRESSURE);
    features[2] = centered(WORLD_AXIS_FLUIDITY);
    features[3] = centered(WORLD_AXIS_ENERGY);
    features[4] = centered(WORLD_AXIS_CPU);
    features[5] = centered(WORLD_AXIS_THERMAL);
    features[6] = centered(WORLD_AXIS_THRASHING);
    features[7] = centered(WORLD_AXIS_STALL);
    features[8] =
        if state.is_available(WORLD_AXIS_PRESSURE) && state.is_available(WORLD_AXIS_THRASHING) {
            (state.values[WORLD_AXIS_PRESSURE] * state.values[WORLD_AXIS_THRASHING]) * 2.0 - 1.0
        } else {
            0.0
        };
    features[9] = if state.is_available(WORLD_AXIS_CPU) && state.is_available(WORLD_AXIS_THERMAL) {
        (state.values[WORLD_AXIS_CPU] * state.values[WORLD_AXIS_THERMAL]) * 2.0 - 1.0
    } else {
        0.0
    };
    features[10] = if context.collector_pressure_alive {
        (context.signal_pressure_velocity * 5.0).clamp(-1.0, 1.0)
    } else {
        0.0
    };
    features[11] = if context.app_launching || context.window_op_active {
        1.0
    } else if context.foreground_idle {
        -1.0
    } else {
        0.0
    };
    features[12] = centered(WORLD_AXIS_LATENCY);

    // Append the twelve new resource values in output order 8..19.
    for axis in V1_STATE_DIM..STATE_DIM {
        features[V1_FEATURE_DIM + axis - V1_STATE_DIM] = centered(axis);
    }
    let availability_start = V1_FEATURE_DIM + (STATE_DIM - V1_STATE_DIM);
    for axis in 0..STATE_DIM {
        features[availability_start + axis] = if state.is_available(axis) { 1.0 } else { -1.0 };
    }
    let context_start = availability_start + STATE_DIM;
    features[context_start] = if context.user_call_in_progress {
        1.0
    } else {
        -1.0
    };
    features[context_start + 1] = if context.user_audio_active { 1.0 } else { -1.0 };
    features[context_start + 2] = if context.user_has_sleep_assertion {
        1.0
    } else {
        -1.0
    };
    features
}

fn observation_valid(
    before: &TelemetryContextSummary,
    target: WorldStateDelta,
    quality: f64,
    timestamp_unix: i64,
    hardware_regime: HardwareRegime,
    installation_id: InstallationId,
) -> bool {
    target.is_finite()
        && target.observed_count() > 0
        && quality.is_finite()
        && quality >= MIN_PREDICTION_QUALITY
        && timestamp_unix >= before.timestamp_unix
        && installation_id.is_known()
        && hardware_regime.is_known()
        && hardware_regime.matches_context(before)
}

fn evict_edge_if_full(edges: &mut BTreeMap<String, CausalEdge>, incoming: &str) {
    if !edges.contains_key(incoming) && edges.len() >= MAX_CAUSAL_EDGES {
        if let Some(key) = edges.keys().next().cloned() {
            edges.remove(&key);
        }
    }
}

fn evict_if_full(
    models: &mut BTreeMap<String, DynamicsRegressor>,
    capacity: usize,
    incoming: &str,
) {
    if !models.contains_key(incoming) && models.len() >= capacity {
        evict_weakest(models);
    }
}

fn evict_weakest(models: &mut BTreeMap<String, DynamicsRegressor>) {
    if let Some(key) = models
        .iter()
        .min_by_key(|(_, model)| (model.last_observed_unix, model.observations))
        .map(|(key, _)| key.clone())
    {
        models.remove(&key);
    }
}

fn bootstrap_weight(sample_id: u64, member: u64) -> f64 {
    let mut value = sample_id.wrapping_add(0x9e37_79b9_7f4a_7c15_u64.wrapping_mul(member + 1));
    value ^= value >> 30;
    value = value.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    value ^= value >> 27;
    value = value.wrapping_mul(0x94d0_49bb_1331_11eb);
    value ^= value >> 31;
    0.70 + (value % 61) as f64 / 100.0
}

fn delta_to_array(delta: WorldStateDelta) -> [f64; STATE_DIM] {
    delta.values()
}

fn array_to_delta_with_axes(values: [f64; STATE_DIM], observed_axes: u32) -> WorldStateDelta {
    WorldStateDelta::from_values(values, observed_axes)
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOCAL_ID: InstallationId = InstallationId(7);
    const FOREIGN_ID: InstallationId = InstallationId(8);

    fn context(cycle: u64, pressure: f64, workload: &str) -> TelemetryContextSummary {
        TelemetryContextSummary {
            cycle,
            timestamp_unix: 1_800_000_000 + cycle as i64,
            workload: workload.to_string(),
            memory_pressure: pressure,
            fluidity_score: 0.80 - pressure * 0.10,
            package_watts: Some(8.0 + pressure * 4.0),
            cpu_max_busy: 0.30 + pressure * 0.20,
            thermal_score: 0.20,
            thermal_available: true,
            thrashing_score: pressure * 1_000.0,
            stall_fraction: pressure * 0.02,
            total_ram_bytes: 16 * 1024 * 1024 * 1024,
            p_core_count: 4,
            e_core_count: 6,
            collector_pressure_alive: true,
            reactor_healthy: true,
            daemon_is_root: true,
            ..TelemetryContextSummary::default()
        }
    }

    fn target(pressure: f64, fluidity: f64) -> WorldStateDelta {
        WorldStateDelta {
            pressure,
            fluidity,
            cpu: pressure * 0.4,
            ..WorldStateDelta::default()
        }
        .with_observed_axes((1_u32 << V1_STATE_DIM) - 1)
    }

    #[test]
    fn legacy_seven_dimensional_models_migrate_without_relabeling_outputs() {
        let legacy_weights: Vec<Vec<f64>> = (0..LEGACY_STATE_DIM)
            .map(|output| {
                (0..LEGACY_FEATURE_DIM)
                    .map(|feature| output as f64 * 100.0 + feature as f64)
                    .collect()
            })
            .collect();
        let member: EnsembleMember = serde_json::from_value(serde_json::json!({
            "weights": legacy_weights,
            "updates": 17
        }))
        .expect("legacy member must migrate");

        assert_eq!(member.updates, 17);
        assert_eq!(member.weights[0][11], 11.0);
        assert_eq!(member.weights[1][11], 111.0);
        assert!(member.weights[2].iter().all(|weight| *weight == 0.0));
        assert_eq!(member.weights[3][0], 200.0, "energy row stays energy");
        assert_eq!(member.weights[7][11], 611.0, "stall row stays stall");
        assert!(member
            .weights
            .iter()
            .all(|row| row[LEGACY_FEATURE_DIM] == 0.0));

        let regressor: DynamicsRegressor = serde_json::from_value(serde_json::json!({
            "residual_variance_ema": [0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7]
        }))
        .expect("legacy variance must migrate");
        assert_eq!(
            &regressor.residual_variance_ema[..V1_STATE_DIM],
            &[0.1, 0.2, 0.0, 0.3, 0.4, 0.5, 0.6, 0.7]
        );
        assert!(regressor.residual_variance_ema[V1_STATE_DIM..]
            .iter()
            .all(|value| *value == 0.0));
    }

    #[test]
    fn v1_eight_dimensional_models_migrate_with_new_axes_unlearned() {
        let v1_weights: Vec<Vec<f64>> = (0..V1_STATE_DIM)
            .map(|output| {
                (0..V1_FEATURE_DIM)
                    .map(|feature| output as f64 * 100.0 + feature as f64)
                    .collect()
            })
            .collect();
        let member: EnsembleMember = serde_json::from_value(serde_json::json!({
            "weights": v1_weights,
            "updates": 23
        }))
        .expect("v1 member must migrate");

        assert_eq!(member.updates, 23);
        for output in 0..V1_STATE_DIM {
            assert_eq!(member.weights[output][0], output as f64 * 100.0);
            assert_eq!(
                member.weights[output][V1_FEATURE_DIM - 1],
                output as f64 * 100.0 + (V1_FEATURE_DIM - 1) as f64
            );
            assert!(member.weights[output][V1_FEATURE_DIM..]
                .iter()
                .all(|weight| *weight == 0.0));
        }
        assert!(member.weights[V1_STATE_DIM..]
            .iter()
            .flatten()
            .all(|weight| *weight == 0.0));

        let regressor: DynamicsRegressor = serde_json::from_value(serde_json::json!({
            "residual_variance_ema": [0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8]
        }))
        .expect("v1 variance must migrate");
        assert_eq!(
            &regressor.residual_variance_ema[..V1_STATE_DIM],
            &[0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8]
        );
        assert!(regressor.residual_variance_ema[V1_STATE_DIM..]
            .iter()
            .all(|value| *value == 0.0));
        assert!(regressor
            .output_evidence_mass
            .iter()
            .all(|value| *value == 0.0));
        assert!(regressor
            .output_validation_samples
            .iter()
            .all(|value| *value == 0));
    }

    #[test]
    fn v2_roundtrip_preserves_support_masks_and_forecast() {
        let mut model = CausalDynamicsModel::new(LOCAL_ID);
        for sample in 0..32 {
            let before = context(sample, 0.25 + (sample % 8) as f64 * 0.04, "coding");
            let target = WorldStateDelta {
                pressure: -0.03,
                fluidity: 0.04,
                cpu: -0.02,
                swap_rate: -0.05,
                ..WorldStateDelta::default()
            }
            .with_observed_axes(
                WorldStateDelta::axis_bit(WORLD_AXIS_PRESSURE)
                    | WorldStateDelta::axis_bit(WORLD_AXIS_FLUIDITY)
                    | WorldStateDelta::axis_bit(WORLD_AXIS_CPU)
                    | WorldStateDelta::axis_bit(WORLD_AXIS_SWAP_RATE),
            );
            model.observe_action(
                "boost:Editor",
                "boost",
                "coding",
                &before,
                target,
                4,
                0.98,
                before.timestamp_unix + 4,
                HardwareRegime::from_context(&before),
                LOCAL_ID,
                sample,
            );
        }
        let now = context(40, 0.45, "coding");
        let before = model
            .predict_action("boost:Editor", "coding", &now, LOCAL_ID)
            .expect("forecast before roundtrip");
        let json = serde_json::to_vec(&model).expect("serialize v2");
        let restored: CausalDynamicsModel = serde_json::from_slice(&json).expect("deserialize v2");
        let restored = restored.sanitized_for_restore(LOCAL_ID, true);
        let after = restored
            .predict_action("boost:Editor", "coding", &now, LOCAL_ID)
            .expect("forecast after roundtrip");

        assert_eq!(restored.schema_version, SCHEMA_VERSION);
        assert_eq!(after.supported_axes, before.supported_axes);
        assert_eq!(
            after.mean_delta.observed_axes,
            before.mean_delta.observed_axes
        );
        assert!(after.mean_delta.roundtrip_equivalent(before.mean_delta));
        assert_eq!(after.ranking_eligible, before.ranking_eligible);
        assert_eq!(after.authoritative, before.authoritative);
    }

    #[test]
    fn schema_one_restore_keeps_weights_only_as_shadow_prior() {
        let mut model = CausalDynamicsModel::new(LOCAL_ID);
        for sample in 0..24 {
            let before = context(sample, 0.35, "coding");
            model.observe_action(
                "boost:Editor",
                "boost",
                "coding",
                &before,
                target(-0.03, 0.03),
                4,
                0.98,
                before.timestamp_unix + 4,
                HardwareRegime::from_context(&before),
                LOCAL_ID,
                sample,
            );
        }
        let key = "coding|boost:Editor";
        let prior_weight = model.action_models[key].members[0].weights[0][0];
        assert_ne!(prior_weight, 0.0);
        model.schema_version = 1;

        let restored = model.sanitized_for_restore(LOCAL_ID, true);
        let regressor = restored
            .action_models
            .get(key)
            .expect("legacy weights retained as prior");
        assert_eq!(regressor.members[0].weights[0][0], prior_weight);
        assert_eq!(regressor.observations, 0);
        assert_eq!(regressor.evidence_mass, 0.0);
        assert_eq!(regressor.validation_samples, 0);
        assert_eq!(regressor.feature_support_samples, 0);
        assert!(regressor
            .output_evidence_mass
            .iter()
            .all(|value| *value == 0.0));
        let now = context(30, 0.35, "coding");
        assert!(
            restored
                .predict_action("boost:Editor", "coding", &now, LOCAL_ID)
                .is_none(),
            "legacy prior must re-earn fresh v2 support before ranking"
        );
    }

    #[test]
    fn future_schema_and_wrong_dimensions_fail_conservatively() {
        let mut future = CausalDynamicsModel::new(LOCAL_ID);
        future.schema_version = SCHEMA_VERSION + 1;
        future
            .action_models
            .insert("boost:Editor".to_string(), DynamicsRegressor::default());
        let restored = future.sanitized_for_restore(LOCAL_ID, true);
        assert_eq!(restored.schema_version, SCHEMA_VERSION);
        assert!(restored.action_models.is_empty());

        let wrong_rows = serde_json::json!({
            "weights": vec![vec![0.0; V1_FEATURE_DIM]; V1_STATE_DIM + 1],
            "updates": 1
        });
        assert!(serde_json::from_value::<EnsembleMember>(wrong_rows).is_err());

        let wrong_width = serde_json::json!({
            "weights": vec![vec![0.0; V1_FEATURE_DIM + 1]; V1_STATE_DIM],
            "updates": 1
        });
        assert!(serde_json::from_value::<EnsembleMember>(wrong_width).is_err());
    }

    #[test]
    fn latency_is_a_first_class_dynamics_dimension() {
        let delta = WorldStateDelta {
            pressure: -0.02,
            fluidity: 0.04,
            latency: -0.12,
            energy: 0.01,
            cpu: -0.03,
            thermal: 0.0,
            thrashing: -0.01,
            stall: -0.02,
            ..WorldStateDelta::default()
        }
        .with_observed_axes((1_u32 << V1_STATE_DIM) - 1);
        assert_eq!(
            array_to_delta_with_axes(delta_to_array(delta), delta.observed_axes),
            delta
        );

        let mut responsive = context(1, 0.30, "coding");
        responsive.perceptual_latency_score = 0.10;
        responsive.perceptual_latency_available = true;
        let mut sluggish = responsive.clone();
        sluggish.perceptual_latency_score = 0.80;
        assert!(
            DynamicsState::from_context(&responsive).utility()
                > DynamicsState::from_context(&sluggish).utility()
        );
    }

    #[test]
    fn learns_state_conditioned_gold_transition_prequentially() {
        let mut model = CausalDynamicsModel::new(LOCAL_ID);
        for sample in 0..48 {
            let pressure = 0.20 + (sample % 12) as f64 * 0.04;
            let before = context(sample, pressure, "coding");
            model.observe_action(
                "boost:Editor",
                "boost",
                "coding",
                &before,
                target(-0.02 - pressure * 0.05, 0.03 + pressure * 0.02),
                4,
                0.98,
                before.timestamp_unix + 4,
                HardwareRegime::from_context(&before),
                LOCAL_ID,
                sample,
            );
        }
        let now = context(60, 0.60, "coding");
        let forecast = model
            .predict_action("boost:Editor", "coding", &now, LOCAL_ID)
            .expect("mature local forecast");
        assert!(forecast.mean_delta.pressure < -0.025);
        assert!(forecast.mean_delta.fluidity > 0.015);
        assert!(forecast.validation_mae < 0.08);
        assert!(forecast.authoritative);
        let metrics = model.metrics(Some(&now));
        assert_eq!(metrics.ranking_eligible_models, 3);
        assert_eq!(metrics.authoritative_models, 2);
    }

    #[test]
    fn same_domain_resource_axes_alone_never_gain_systemic_ranking_authority() {
        let mut model = CausalDynamicsModel::new(LOCAL_ID);
        for sample in 0..48 {
            let before = context(sample, 0.35 + (sample % 6) as f64 * 0.02, "coding");
            let target = WorldStateDelta {
                compressor: -0.03,
                swap_rate: -0.04,
                ..WorldStateDelta::default()
            }
            .with_observed_axes(
                WorldStateDelta::axis_bit(WORLD_AXIS_COMPRESSOR)
                    | WorldStateDelta::axis_bit(WORLD_AXIS_SWAP_RATE),
            );
            model.observe_action(
                "memorystatus:worker",
                "memorystatus",
                "coding",
                &before,
                target,
                4,
                0.98,
                before.timestamp_unix + 4,
                HardwareRegime::from_context(&before),
                LOCAL_ID,
                sample,
            );
        }
        let now = context(60, 0.45, "coding");
        let forecast = model
            .predict_action("memorystatus:worker", "coding", &now, LOCAL_ID)
            .expect("mature resource-only forecast remains inspectable");

        assert_eq!(forecast.supported_axes.count_ones(), 2);
        assert!(!forecast.ranking_eligible);
        assert!(!forecast.authoritative);
    }

    #[test]
    fn foreign_installation_never_gets_a_forecast() {
        let mut model = CausalDynamicsModel::new(LOCAL_ID);
        for sample in 0..8 {
            let before = context(sample, 0.4, "coding");
            model.observe_action(
                "boost:Editor",
                "boost",
                "coding",
                &before,
                target(-0.03, 0.02),
                4,
                1.0,
                before.timestamp_unix + 4,
                HardwareRegime::from_context(&before),
                LOCAL_ID,
                sample,
            );
        }
        let now = context(12, 0.4, "coding");
        assert!(model
            .predict_action("boost:Editor", "coding", &now, FOREIGN_ID)
            .is_none());
        let restored = model.sanitized_for_restore(FOREIGN_ID, false);
        assert_eq!(restored.metrics(Some(&now)).action_models, 0);
    }

    #[test]
    fn baseline_learns_only_contiguous_same_workload_windows() {
        let mut model = CausalDynamicsModel::new(LOCAL_ID);
        for cycle in 1..24 {
            let before = context(cycle, 0.40, "coding");
            let after = context(cycle + 1, 0.39, "coding");
            model.observe_no_action(&before, &after, 0.98, LOCAL_ID);
        }
        let now = context(30, 0.50, "coding");
        let forecast = model
            .predict_baseline_from_state(
                "coding",
                &now,
                DynamicsState::from_context(&now),
                LOCAL_ID,
            )
            .expect("baseline forecast");
        assert!(forecast.mean_delta.pressure < 0.0);

        let before = context(31, 0.40, "coding");
        let after = context(32, 0.90, "gaming");
        let updates = model.no_action_updates;
        model.observe_no_action(&before, &after, 1.0, LOCAL_ID);
        assert_eq!(model.no_action_updates, updates);
    }

    #[test]
    fn immature_model_remains_shadow_only() {
        let mut model = CausalDynamicsModel::new(LOCAL_ID);
        for sample in 0..6 {
            let before = context(sample, 0.4, "coding");
            model.observe_action(
                "boost:Editor",
                "boost",
                "coding",
                &before,
                target(-0.03, 0.02),
                4,
                1.0,
                before.timestamp_unix + 4,
                HardwareRegime::from_context(&before),
                LOCAL_ID,
                sample,
            );
        }
        let now = context(10, 0.4, "coding");
        let forecast = model
            .predict_action("boost:Editor", "coding", &now, LOCAL_ID)
            .expect("exploratory forecast");
        assert!(!forecast.authoritative);
        let metrics = model.metrics(Some(&now));
        assert_eq!(metrics.phase, DynamicsAuthorityPhase::Shadow);
        assert_eq!(metrics.ranking_eligible_models, 0);
        assert_eq!(metrics.authoritative_models, 0);
    }

    #[test]
    fn noisy_model_cannot_earn_authority_from_sample_count_alone() {
        let mut model = CausalDynamicsModel::new(LOCAL_ID);
        for sample in 0..80 {
            let before = context(sample, 0.4, "coding");
            let direction = if sample % 2 == 0 { 0.35 } else { -0.35 };
            model.observe_action(
                "boost:Editor",
                "boost",
                "coding",
                &before,
                target(direction, -direction),
                4,
                1.0,
                before.timestamp_unix + 4,
                HardwareRegime::from_context(&before),
                LOCAL_ID,
                sample,
            );
        }
        let now = context(100, 0.4, "coding");
        let forecast = model
            .predict_action("boost:Editor", "coding", &now, LOCAL_ID)
            .expect("mature but noisy forecast");
        assert!(forecast.effective_evidence >= MIN_AUTHORITATIVE_EVIDENCE);
        assert!(forecast.validation_mae > MAX_AUTHORITATIVE_MAE);
        assert!(!forecast.authoritative);
    }

    #[test]
    fn hardware_regime_change_resets_action_authority() {
        let mut model = CausalDynamicsModel::new(LOCAL_ID);
        for sample in 0..24 {
            let before = context(sample, 0.4, "coding");
            model.observe_action(
                "boost:Editor",
                "boost",
                "coding",
                &before,
                target(-0.03, 0.02),
                4,
                1.0,
                before.timestamp_unix + 4,
                HardwareRegime::from_context(&before),
                LOCAL_ID,
                sample,
            );
        }
        let mut changed = context(30, 0.4, "coding");
        changed.p_core_count = 2;
        changed.e_core_count = 6;
        model.observe_action(
            "boost:Editor",
            "boost",
            "coding",
            &changed,
            target(-0.01, 0.01),
            4,
            1.0,
            changed.timestamp_unix + 4,
            HardwareRegime::from_context(&changed),
            LOCAL_ID,
            99,
        );
        assert!(model
            .predict_action("boost:Editor", "coding", &changed, LOCAL_ID)
            .is_none());
    }

    #[test]
    fn corrupt_or_oversized_persisted_models_are_sanitized() {
        let mut model = CausalDynamicsModel::new(LOCAL_ID);
        for sample in 0..(MAX_ACTION_MODELS as u64 + 20) {
            let before = context(sample, 0.4, "coding");
            model.observe_action(
                &format!("boost:p{sample}"),
                "boost",
                "coding",
                &before,
                target(-0.01, 0.01),
                4,
                1.0,
                before.timestamp_unix + 4,
                HardwareRegime::from_context(&before),
                LOCAL_ID,
                sample,
            );
        }
        assert!(model.action_models.len() <= MAX_ACTION_MODELS);
        let persisted_bytes = serde_json::to_vec(&model).expect("serialize bounded model");
        assert!(persisted_bytes.len() < 8 * 1024 * 1024);
        if let Some(regressor) = model.action_models.values_mut().next() {
            regressor.members[0].weights[0][0] = f64::NAN;
        }
        let restored = model.sanitized_for_restore(LOCAL_ID, true);
        assert!(restored.action_models.len() < MAX_ACTION_MODELS);
        assert!(restored
            .action_models
            .values()
            .flat_map(|regressor| regressor.members.iter())
            .flat_map(|member| member.weights.iter().flatten())
            .all(|weight| weight.is_finite()));
    }

    #[test]
    fn contextual_keys_survive_persistence_at_the_documented_bounds() {
        let mut model = CausalDynamicsModel::new(LOCAL_ID);
        let action = "a".repeat(320);
        let workload = "w".repeat(64);
        for sample in 0..4 {
            let before = context(sample, 0.4, &workload);
            model.observe_action(
                &action,
                "boost",
                &workload,
                &before,
                target(-0.01, 0.01),
                4,
                1.0,
                before.timestamp_unix + 4,
                HardwareRegime::from_context(&before),
                LOCAL_ID,
                sample,
            );
        }
        let contextual_key = format!("{workload}|{action}");
        assert!(contextual_key.len() > 320);
        let restored = model.sanitized_for_restore(LOCAL_ID, true);
        assert!(restored.action_models.contains_key(&contextual_key));
    }

    #[test]
    fn ten_thousand_ensemble_queries_remain_bounded() {
        let mut model = CausalDynamicsModel::new(LOCAL_ID);
        for sample in 0..40 {
            let before = context(sample, 0.4, "coding");
            model.observe_action(
                "boost:Editor",
                "boost",
                "coding",
                &before,
                target(-0.03, 0.02),
                4,
                1.0,
                before.timestamp_unix + 4,
                HardwareRegime::from_context(&before),
                LOCAL_ID,
                sample,
            );
        }
        let now = context(100, 0.4, "coding");
        let started = std::time::Instant::now();
        let mut checksum = 0.0;
        for _ in 0..10_000 {
            checksum += model
                .predict_action("boost:Editor", "coding", &now, LOCAL_ID)
                .expect("forecast")
                .mean_delta
                .fluidity;
        }
        let elapsed = started.elapsed();
        eprintln!("causal_dynamics_10k: {elapsed:?}");
        assert!(checksum.is_finite());
        assert!(elapsed < std::time::Duration::from_secs(2));
    }

    #[test]
    fn publication_revision_is_bounded() {
        let mut model = CausalDynamicsModel::new(LOCAL_ID);
        for sample in 0..17 {
            let before = context(sample, 0.4, "coding");
            model.observe_action(
                "boost:Editor",
                "boost",
                "coding",
                &before,
                target(-0.03, 0.02),
                4,
                1.0,
                before.timestamp_unix + 4,
                HardwareRegime::from_context(&before),
                LOCAL_ID,
                sample,
            );
        }
        assert_eq!(model.publication_revision(), 3);
    }

    #[test]
    fn passive_gold_cannot_make_an_edge_trusted() {
        let mut model = CausalDynamicsModel::new(LOCAL_ID);
        let before = context(1, 0.4, "coding");
        model.observe_action(
            "boost:Editor",
            "boost",
            "coding",
            &before,
            target(-0.03, 0.02),
            4,
            0.98,
            before.timestamp_unix + 4,
            HardwareRegime::from_context(&before),
            LOCAL_ID,
            8,
        );
        let edge = model
            .causal_edge("boost:Editor")
            .expect("passive Gold records an edge");
        assert!(edge.passive_support > 0);
        assert_eq!(edge.interventional_support, 0);
        assert!(!edge.trusted);
        assert_eq!(model.metrics(None).trusted_edges, 0);
    }

    fn pair_promotion(sample_id: u64, evidence_id: u128) -> EvidencePromotion {
        use crate::engine::credit_assignment::attribute;
        use crate::engine::decision_ledger::{
            DecisionId, MeasurementWindow, ObservedOutcome, TelemetryOutcomeSample,
        };
        use crate::engine::evidence::EvidenceCandidate;
        use crate::engine::telemetry_medallion::EvidenceTier;

        let measured = |action_id, decision_id, pre: &TelemetryContextSummary, post| {
            ObservedOutcome::measured(
                action_id,
                DecisionId(decision_id),
                TelemetryOutcomeSample::for_test(
                    pre,
                    post,
                    MeasurementWindow {
                        opened_cycle: pre.cycle,
                        closed_cycle: post.cycle,
                        horizon_cycles: post.cycle.saturating_sub(pre.cycle),
                    },
                    0.12,
                    0.93,
                    EvidenceProvenance::ObservedLocal,
                    EvidenceTier::Gold,
                ),
            )
            .expect("telemetry supplied both ends of a window")
        };
        let control_pre = context(10, 0.62, "coding");
        let control_post = context(13, 0.55, "coding");
        let treatment_pre = context(20, 0.62, "coding");
        let treatment_post = context(23, 0.41, "coding");
        let control = attribute(&measured(7, 11, &control_pre, &control_post), &[]);
        let treatment = attribute(
            &measured(sample_id, 21, &treatment_pre, &treatment_post),
            &[],
        );
        let candidate = EvidenceCandidate::from_attributed_pair(evidence_id, &treatment, &control)
            .expect("a local comparison is a candidate");
        let now = treatment_post.timestamp_unix;
        EvidencePromotion {
            evidence_id: EvidenceId(evidence_id),
            candidate,
            acceptance_sequence: 1,
            confidence: 0.92,
            repetitions: 3,
            contradiction_count: 0,
            first_seen_unix: now,
            last_verified_unix: now,
        }
    }

    #[test]
    fn promote_copies_observed_effect_into_the_trusted_forecast() {
        let mut model = CausalDynamicsModel::new(LOCAL_ID);
        for sample in 1..=40 {
            let before = context(sample, 0.40, "coding");
            model.observe_action(
                "boost:Editor",
                "boost",
                "coding",
                &before,
                target(-0.01, 0.06),
                4,
                0.98,
                before.timestamp_unix + 4,
                HardwareRegime::from_context(&before),
                LOCAL_ID,
                sample,
            );
        }
        let now = context(60, 0.40, "coding");
        let before = model
            .predict_action("boost:Editor", "coding", &now, LOCAL_ID)
            .expect("passive Gold already forecasts");
        assert!(before.evidence_id.is_none());
        assert_ne!(
            before.mean_delta,
            WorldStateDelta::default(),
            "a passive-only edge must not overlay a default-zero effect"
        );

        let promotion = pair_promotion(40, 91);
        let pair_effect = promotion.candidate.observed_effect();
        assert_ne!(
            pair_effect, before.mean_delta,
            "the pair comparison is not the passive Gold mean"
        );
        // All cadence offsets must publish a trust-changing promotion. It
        // cannot depend on unrelated future observational samples arriving.
        for offset in 0..PUBLICATION_CADENCE {
            let mut candidate_model = model.clone();
            candidate_model.revision = 40 + offset;
            let published = candidate_model.publication_revision();
            assert!(
                candidate_model.promote_interventional(&promotion, promotion.last_verified_unix)
            );
            assert!(
                candidate_model.publication_revision() > published,
                "cadence offset {offset}"
            );
        }
        assert!(model.promote_interventional(&promotion, promotion.last_verified_unix));

        let after = model
            .predict_action("boost:Editor", "coding", &now, LOCAL_ID)
            .expect("trusted forecast");
        assert_eq!(after.evidence_id, Some(EvidenceId(91)));
        assert_eq!(
            after.mean_delta, pair_effect,
            "the trusted forecast must carry the pair's measured effect"
        );
        assert_ne!(
            before.mean_delta, after.mean_delta,
            "promote must copy observed_effect into the forecast"
        );
    }
}

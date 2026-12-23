//! Joint-Embedding Predictive Architecture for Apollo system state.
//!
//! Representation + multi-horizon prediction in latent space. Not an
//! actuator, not causal evidence, not a promoter. World Model
//! consumes the latents for observational vs interventional imagination;
//! RSI may observe residuals as a proposal signal only.
//!
//! `z_t = encode(state_t)`
//! `ẑ_{t+k} = predict(z_t, context, candidate)`
//! later: `ẑ_{t+k} ↔ z_{t+k}`
//!
//! Training is a bounded EMA target encoder (LeCun JEPA / BYOL) plus one
//! SGD step per admitted tick. No autodiff crate. Weights stay finite or
//! the runtime abstains.
//!
//! Platform-neutral: [`JepaObservation`] is filled by the daemon from
//! telemetry + [`CapabilityGraph`] summaries. This module never calls
//! macOS sysctls.

#![allow(clippy::needless_range_loop)] // Indexed matmul over fixed LATENT_DIM.

use serde::{Deserialize, Serialize};

pub const LATENT_DIM: usize = 16;
pub const FEATURE_DIM: usize = 16;
pub const ACTION_DIM: usize = 2;
pub const HORIZON_DIM: usize = 2;
pub const PREDICTOR_IN: usize = LATENT_DIM + ACTION_DIM + HORIZON_DIM;
pub const HORIZONS: [u8; 4] = [1, 2, 4, 8];
pub const DEFAULT_HORIZON: u8 = 2;
const EMA_TAU: f64 = 0.99;
const LEARN_RATE: f64 = 0.02;
const WEIGHT_CLAMP: f64 = 4.0;
const MAX_STALE_CYCLES: u64 = 8;
const JEPA_SCHEMA: u16 = 2;
const MAX_PERSISTED_BYTES: usize = 64 * 1024;
const INFERENCE_BUDGET_US: u128 = 2_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PredictionKind {
    Observational,
    Interventional,
}

impl PredictionKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Observational => "observational",
            Self::Interventional => "interventional",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum JepaVerdict {
    Ready,
    Abstain,
    Unknown,
    Stale,
    Ood,
}

impl JepaVerdict {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::Abstain => "abstain",
            Self::Unknown => "unknown",
            Self::Stale => "stale",
            Self::Ood => "ood",
        }
    }

    pub fn is_usable(self) -> bool {
        self == Self::Ready
    }
}

/// Platform-neutral observation. Values are expected in `[0, 1]` except
/// `cycle` / `unix_ms` / `capability_revision`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct JepaObservation {
    pub cycle: u64,
    pub unix_ms: u64,
    pub cpu: f64,
    pub gpu: f64,
    pub memory: f64,
    pub swap: f64,
    pub pressure: f64,
    pub thermal: f64,
    pub latency: f64,
    pub p95: f64,
    pub qos: f64,
    pub stutter: f64,
    pub regime: f64,
    pub foreground: f64,
    pub capability: f64,
    pub last_intervention: f64,
    pub scars: f64,
    pub temporal: f64,
}

impl Default for JepaObservation {
    fn default() -> Self {
        Self {
            cycle: 0,
            unix_ms: 0,
            cpu: 0.0,
            gpu: 0.0,
            memory: 0.0,
            swap: 0.0,
            pressure: 0.0,
            thermal: 0.0,
            latency: 0.0,
            p95: 0.0,
            qos: 1.0,
            stutter: 0.0,
            regime: 0.0,
            foreground: 0.0,
            capability: 0.0,
            last_intervention: 0.0,
            scars: 0.0,
            temporal: 0.0,
        }
    }
}

impl JepaObservation {
    pub fn features(self) -> [f64; FEATURE_DIM] {
        [
            self.cpu,
            self.gpu,
            self.memory,
            self.swap,
            self.pressure,
            self.thermal,
            self.latency,
            self.p95,
            self.qos,
            self.stutter,
            self.regime,
            self.foreground,
            self.capability,
            self.last_intervention,
            self.scars,
            self.temporal,
        ]
        .map(unit)
    }

    pub fn is_finite(self) -> bool {
        [
            self.cpu,
            self.gpu,
            self.memory,
            self.swap,
            self.pressure,
            self.thermal,
            self.latency,
            self.p95,
            self.qos,
            self.stutter,
            self.regime,
            self.foreground,
            self.capability,
            self.last_intervention,
            self.scars,
            self.temporal,
        ]
        .iter()
        .all(|value| value.is_finite())
            && self.unix_ms > 0
            && self.cycle > 0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct LatentState {
    pub cycle: u64,
    pub unix_ms: u64,
    pub z: [f64; LATENT_DIM],
    pub hash: u64,
}

impl LatentState {
    pub fn from_vector(cycle: u64, unix_ms: u64, z: [f64; LATENT_DIM]) -> Option<Self> {
        if !z.iter().all(|value| value.is_finite()) {
            return None;
        }
        Some(Self {
            cycle,
            unix_ms,
            z,
            hash: latent_hash(&z),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JepaPrediction {
    pub kind: PredictionKind,
    pub horizon: u8,
    pub candidate: String,
    pub z_hat: [f64; LATENT_DIM],
    pub confidence: f64,
    pub uncertainty: f64,
    pub residual: f64,
    pub novelty: f64,
    pub drift: f64,
    pub temporal_consistency: f64,
    pub verdict: JepaVerdict,
    pub cycle: u64,
    pub latent_hash: u64,
}

impl JepaPrediction {
    pub fn abstain(kind: PredictionKind, horizon: u8, cycle: u64, reason: JepaVerdict) -> Self {
        Self {
            kind,
            horizon,
            candidate: "noop".to_string(),
            z_hat: [0.0; LATENT_DIM],
            confidence: 0.0,
            uncertainty: 1.0,
            residual: 0.0,
            novelty: 0.0,
            drift: 0.0,
            temporal_consistency: 0.0,
            verdict: reason,
            cycle,
            latent_hash: 0,
        }
    }
}

/// Ranking-only forecast for the World Model. Never changes a Gold veto.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JepaWorldForecast {
    pub cycle: u64,
    pub observational: JepaPrediction,
    pub interventional: Vec<(String, JepaPrediction)>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct JepaStatus {
    pub verdict: String,
    pub horizon: u8,
    pub residual_ema: f64,
    pub novelty: f64,
    pub drift: f64,
    pub temporal_consistency: f64,
    pub ood: bool,
    pub disagreement: f64,
    pub predictions_open: u64,
    pub encoder_hash: u64,
    pub generation: u64,
    pub parent_generation: Option<u64>,
    pub inference_us: u64,
    pub preferred_compute: String,
    pub last_insight: String,
    pub intent_class: String,
    pub intent_abstain: bool,
    /// Why the last `step` refused a usable inference. Empty when Ready.
    #[serde(default)]
    pub abstain_reason: String,
    #[serde(default)]
    pub inferences_attempted: u64,
    #[serde(default)]
    pub inferences_accepted: u64,
    #[serde(default)]
    pub last_success_cycle: u64,
}

impl Default for JepaStatus {
    fn default() -> Self {
        Self {
            verdict: JepaVerdict::Unknown.as_str().to_string(),
            horizon: DEFAULT_HORIZON,
            residual_ema: 0.0,
            novelty: 0.0,
            drift: 0.0,
            temporal_consistency: 0.0,
            ood: false,
            disagreement: 0.0,
            predictions_open: 0,
            encoder_hash: 0,
            generation: 0,
            parent_generation: None,
            inference_us: 0,
            preferred_compute: "cpu-utility".to_string(),
            last_insight: String::new(),
            intent_class: String::new(),
            intent_abstain: true,
            abstain_reason: String::new(),
            inferences_attempted: 0,
            inferences_accepted: 0,
            last_success_cycle: 0,
        }
    }
}

mod f64_bits {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub fn serialize<S: Serializer>(values: &[f64], serializer: S) -> Result<S::Ok, S::Error> {
        values
            .iter()
            .map(|value| value.to_bits())
            .collect::<Vec<u64>>()
            .serialize(serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<f64>, D::Error> {
        Ok(Vec::<u64>::deserialize(deserializer)?
            .into_iter()
            .map(f64::from_bits)
            .collect())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct LinearMap {
    rows: usize,
    cols: usize,
    #[serde(with = "f64_bits")]
    w: Vec<f64>,
    #[serde(with = "f64_bits")]
    b: Vec<f64>,
}

impl LinearMap {
    fn identity_like(dim: usize) -> Self {
        let mut w = vec![0.0; dim * dim];
        for i in 0..dim {
            w[i * dim + i] = 1.0;
        }
        Self {
            rows: dim,
            cols: dim,
            w,
            b: vec![0.0; dim],
        }
    }

    fn predictor() -> Self {
        let mut w = vec![0.0; LATENT_DIM * PREDICTOR_IN];
        for i in 0..LATENT_DIM {
            w[i * PREDICTOR_IN + i] = 1.0;
            // Action/horizon columns start non-zero so observational vs
            // interventional latents differ before any SGD has run.
            w[i * PREDICTOR_IN + LATENT_DIM] = 0.18 * (((i % 3) as f64) - 1.0);
            w[i * PREDICTOR_IN + LATENT_DIM + 1] = 0.12 * (((i % 5) as f64) - 2.0) / 2.0;
            w[i * PREDICTOR_IN + LATENT_DIM + 2] = 0.06;
            w[i * PREDICTOR_IN + LATENT_DIM + 3] = 0.03;
        }
        Self {
            rows: LATENT_DIM,
            cols: PREDICTOR_IN,
            w,
            b: vec![0.0; LATENT_DIM],
        }
    }

    fn apply(&self, input: &[f64]) -> [f64; LATENT_DIM] {
        let mut out = [0.0; LATENT_DIM];
        if self.rows != LATENT_DIM || input.len() != self.cols || self.b.len() != LATENT_DIM {
            return out;
        }
        for i in 0..LATENT_DIM {
            let mut acc = self.b[i];
            let row = i * self.cols;
            for j in 0..self.cols {
                acc += self.w[row + j] * input[j];
            }
            out[i] = tanh_sat(acc);
        }
        out
    }

    fn sgd(&mut self, input: &[f64], grad_out: &[f64; LATENT_DIM], lr: f64) {
        if input.len() != self.cols || self.b.len() != LATENT_DIM {
            return;
        }
        for i in 0..LATENT_DIM {
            if !grad_out[i].is_finite() {
                continue;
            }
            self.b[i] = clamp_w(self.b[i] - lr * grad_out[i]);
            let row = i * self.cols;
            for j in 0..self.cols {
                self.w[row + j] = clamp_w(self.w[row + j] - lr * grad_out[i] * input[j]);
            }
        }
    }

    fn ema_from(&mut self, other: &Self, tau: f64) {
        if self.w.len() != other.w.len() || self.b.len() != other.b.len() {
            return;
        }
        for (dst, src) in self.b.iter_mut().zip(other.b.iter()) {
            *dst = tau * *dst + (1.0 - tau) * *src;
        }
        for (dst, src) in self.w.iter_mut().zip(other.w.iter()) {
            *dst = tau * *dst + (1.0 - tau) * *src;
        }
    }

    fn is_finite(&self) -> bool {
        self.rows == LATENT_DIM
            && self.b.len() == LATENT_DIM
            && self.cols.checked_mul(self.rows) == Some(self.w.len())
            && self.b.iter().chain(&self.w).all(|v| v.is_finite())
    }

    fn hash(&self) -> u64 {
        self.w
            .iter()
            .chain(&self.b)
            .flat_map(|v| v.to_le_bytes())
            .fold(0xcbf29ce484222325u64, |hash, b| {
                (hash ^ u64::from(b)).wrapping_mul(0x100000001b3)
            })
    }
}

#[derive(Debug, Clone)]
struct PendingPrediction {
    due: u64,
    features: [f64; FEATURE_DIM],
    input: [f64; PREDICTOR_IN],
    hidden: [f64; LATENT_DIM],
    predicted: [f64; LATENT_DIM],
}

// Keep the v2 field for old readers, but never resume an in-flight label
// across a checkpoint. The issue-time activations stay in memory only.
fn empty_pending<S: serde::Serializer>(
    _: &[PendingPrediction],
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.collect_seq(std::iter::empty::<u8>())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JepaRuntime {
    schema: u16,
    context: LinearMap,
    target: LinearMap,
    predictor: LinearMap,
    predictor_out: LinearMap,
    last_cycle: u64,
    last_unix_ms: u64,
    last_z: Option<[f64; LATENT_DIM]>,
    #[serde(skip_deserializing, serialize_with = "empty_pending")]
    pending: Vec<PendingPrediction>,
    residual_ema: f64,
    novelty_ema: f64,
    drift_ema: f64,
    consistency_ema: f64,
    horizon: u8,
    ticks: u64,
    #[serde(skip)]
    source_samples: u64,
    #[serde(skip)]
    source_has_label: bool,
    last_verdict: JepaVerdict,
    last_ood: bool,
    generation: u64,
    last_inference_us: u64,
    #[serde(default)]
    last_abstain_reason: String,
    #[serde(default)]
    inferences_attempted: u64,
    #[serde(default)]
    inferences_accepted: u64,
    #[serde(default)]
    last_success_cycle: u64,
}

impl Default for JepaRuntime {
    fn default() -> Self {
        Self::new()
    }
}

impl JepaRuntime {
    /// New daemon timeline, not new learned parameters or generation.
    pub fn begin_daemon_epoch(&mut self) {
        self.censor_observation_gap();
        self.last_cycle = 0;
        self.last_unix_ms = 0;
        self.last_success_cycle = 0;
        self.last_verdict = JepaVerdict::Unknown;
        self.last_ood = false;
        self.last_abstain_reason = "epoch-warmup".to_string();
    }

    pub fn censor_observation_gap(&mut self) {
        self.pending.clear();
        self.last_z = None;
        self.source_samples = 0;
        self.source_has_label = false;
        self.last_success_cycle = 0;
        self.last_verdict = JepaVerdict::Unknown;
        self.last_ood = false;
        self.last_abstain_reason.clear();
        self.last_abstain_reason.push_str("observation-gap");
    }

    pub fn new() -> Self {
        let context = LinearMap::identity_like(LATENT_DIM);
        Self {
            schema: JEPA_SCHEMA,
            target: context.clone(),
            context,
            predictor: LinearMap::predictor(),
            predictor_out: LinearMap::identity_like(LATENT_DIM),
            last_cycle: 0,
            last_unix_ms: 0,
            last_z: None,
            pending: Vec::new(),
            residual_ema: 0.0,
            novelty_ema: 0.0,
            drift_ema: 0.0,
            consistency_ema: 0.5,
            horizon: DEFAULT_HORIZON,
            ticks: 0,
            source_samples: 0,
            source_has_label: false,
            last_verdict: JepaVerdict::Unknown,
            last_ood: false,
            generation: 0,
            last_inference_us: 0,
            last_abstain_reason: String::new(),
            inferences_attempted: 0,
            inferences_accepted: 0,
            last_success_cycle: 0,
        }
    }

    pub fn set_horizon(&mut self, horizon: u8) {
        if HORIZONS.contains(&horizon) && horizon != self.horizon {
            self.censor_observation_gap();
            self.horizon = horizon;
        }
    }

    pub fn horizon(&self) -> u8 {
        self.horizon
    }

    pub fn residual_ema(&self) -> f64 {
        self.residual_ema
    }

    pub fn novelty(&self) -> f64 {
        self.novelty_ema
    }

    pub fn ood(&self) -> bool {
        self.last_ood
    }

    pub fn encoder_hash(&self) -> u64 {
        self.context.hash() ^ self.predictor.hash() ^ self.predictor_out.hash()
    }

    pub fn last_inference_us(&self) -> u64 {
        self.last_inference_us
    }

    pub fn last_latent(&self) -> Option<[f64; LATENT_DIM]> {
        self.last_z
    }

    pub fn set_generation(&mut self, generation: u64) {
        if generation != self.generation {
            self.censor_observation_gap();
        }
        self.generation = generation;
    }

    pub fn status(&self) -> JepaStatus {
        JepaStatus {
            verdict: self.last_verdict.as_str().to_string(),
            horizon: self.horizon,
            residual_ema: self.residual_ema,
            novelty: self.novelty_ema,
            drift: self.drift_ema,
            temporal_consistency: self.consistency_ema,
            ood: self.last_ood,
            disagreement: 0.0,
            predictions_open: self.pending.len() as u64,
            encoder_hash: self.encoder_hash(),
            generation: self.generation,
            parent_generation: None,
            inference_us: self.last_inference_us,
            preferred_compute: String::new(),
            last_insight: String::new(),
            intent_class: String::new(),
            // This object has no intent model. CognitiveCore overwrites these
            // two fields from the companion plane when a report exists.
            intent_abstain: true,
            abstain_reason: self.last_abstain_reason.clone(),
            inferences_attempted: self.inferences_attempted,
            inferences_accepted: self.inferences_accepted,
            last_success_cycle: self.last_success_cycle,
        }
    }

    fn abstain_step(
        &mut self,
        kind: PredictionKind,
        cycle: u64,
        verdict: JepaVerdict,
        reason: &'static str,
    ) -> JepaPrediction {
        self.censor_observation_gap();
        self.inferences_attempted = self.inferences_attempted.saturating_add(1);
        self.last_verdict = verdict;
        self.last_abstain_reason = reason.to_string();
        JepaPrediction::abstain(kind, self.horizon, cycle, verdict)
    }

    /// Encode + predict + (when a pending horizon matures) learn. One SGD
    /// step. Abstains on non-finite, backwards time, stale, or corrupt weights.
    pub fn step(
        &mut self,
        observation: JepaObservation,
        candidate: &str,
        kind: PredictionKind,
    ) -> JepaPrediction {
        if kind == PredictionKind::Interventional {
            return self.predict_only(observation, candidate, kind, self.horizon);
        }
        if self.validate().is_err() {
            return self.abstain_step(
                kind,
                observation.cycle,
                JepaVerdict::Abstain,
                "dirty-weights",
            );
        }
        if !observation.is_finite() {
            return self.abstain_step(kind, observation.cycle, JepaVerdict::Abstain, "non-finite");
        }
        if self.last_unix_ms > 0 && observation.unix_ms < self.last_unix_ms {
            return self.abstain_step(
                kind,
                observation.cycle,
                JepaVerdict::Abstain,
                "clock-went-backwards",
            );
        }
        if self.last_cycle > 0 && observation.cycle <= self.last_cycle {
            return self.abstain_step(
                kind,
                observation.cycle,
                JepaVerdict::Abstain,
                "clock-went-backwards",
            );
        }
        if self.last_cycle > 0
            && observation.cycle.saturating_sub(self.last_cycle) > MAX_STALE_CYCLES
        {
            // Drop the unpaired pending window so we do not learn across the
            // gap. Advance the clock: leaving last_cycle frozen made every
            // later tick look stale too.
            self.last_cycle = observation.cycle;
            self.last_unix_ms = observation.unix_ms;
            return self.abstain_step(kind, observation.cycle, JepaVerdict::Stale, "stale");
        }

        let x = observation.features();
        self.settle_pending(&x, observation.cycle);
        let z = self.context.apply(&x);
        let Some(latent) = LatentState::from_vector(observation.cycle, observation.unix_ms, z)
        else {
            return self.abstain_step(kind, observation.cycle, JepaVerdict::Abstain, "non-finite");
        };

        let novelty = match self.last_z {
            Some(prev) => l2(&z, &prev).min(2.0) / 2.0,
            None => 0.5,
        };
        let drift = novelty;
        self.novelty_ema = ema(self.novelty_ema, novelty);
        self.drift_ema = ema(self.drift_ema, drift);
        let warmed = self.source_samples >= 4 && self.source_has_label;
        let ood = warmed && self.novelty_ema > 0.65 && self.ticks > 16;
        self.last_ood = ood;

        let started = std::time::Instant::now();
        let input = Self::predictor_input(&z, candidate, self.horizon);
        let hidden = self.predictor.apply(&input);
        let z_hat = self.predictor_out.apply(&hidden);
        self.last_inference_us = started.elapsed().as_micros().min(u128::from(u64::MAX)) as u64;
        if u128::from(self.last_inference_us) > INFERENCE_BUDGET_US {
            return self.abstain_step(
                kind,
                observation.cycle,
                JepaVerdict::Abstain,
                "inference-budget",
            );
        }
        self.inferences_attempted = self.inferences_attempted.saturating_add(1);
        let residual = match self.last_z {
            Some(_) if self.ticks > 0 => self.residual_ema,
            _ => 0.5,
        };
        let uncertainty = (0.35 * self.novelty_ema + 0.65 * residual).clamp(0.0, 1.0);
        let confidence = ((1.0 - uncertainty) * (-residual).exp()).clamp(0.0, 1.0);
        let verdict = if ood {
            self.last_abstain_reason = "ood".to_string();
            JepaVerdict::Ood
        } else if !warmed {
            self.last_abstain_reason = "warmup".to_string();
            JepaVerdict::Unknown
        } else {
            self.last_abstain_reason.clear();
            self.inferences_accepted = self.inferences_accepted.saturating_add(1);
            self.last_success_cycle = observation.cycle;
            JepaVerdict::Ready
        };
        self.last_verdict = verdict;
        self.last_z = Some(z);
        self.last_cycle = observation.cycle;
        self.last_unix_ms = observation.unix_ms;
        self.ticks = self.ticks.saturating_add(1);
        self.source_samples = self.source_samples.saturating_add(1);
        if let Some(due) = observation.cycle.checked_add(u64::from(self.horizon)) {
            self.pending.push(PendingPrediction {
                due,
                features: x,
                input,
                hidden,
                predicted: z_hat,
            });
        }

        JepaPrediction {
            kind,
            horizon: self.horizon,
            candidate: candidate.chars().take(48).collect(),
            z_hat,
            confidence,
            uncertainty,
            residual: self.residual_ema,
            novelty: self.novelty_ema,
            drift: self.drift_ema,
            temporal_consistency: self.consistency_ema,
            verdict,
            cycle: observation.cycle,
            latent_hash: latent.hash,
        }
    }

    pub fn predict_only(
        &self,
        observation: JepaObservation,
        candidate: &str,
        kind: PredictionKind,
        horizon: u8,
    ) -> JepaPrediction {
        if !observation.is_finite() || self.validate().is_err() {
            return JepaPrediction::abstain(kind, horizon, observation.cycle, JepaVerdict::Abstain);
        }
        let horizon = if HORIZONS.contains(&horizon) {
            horizon
        } else {
            self.horizon
        };
        let z = self.context.apply(&observation.features());
        let z_hat = self.predict_latent(&z, candidate, horizon);
        let uncertainty = (0.35 * self.novelty_ema + 0.65 * self.residual_ema).clamp(0.0, 1.0);
        JepaPrediction {
            kind,
            horizon,
            candidate: candidate.chars().take(48).collect(),
            z_hat,
            confidence: ((1.0 - uncertainty) * (-self.residual_ema).exp()).clamp(0.0, 1.0),
            uncertainty,
            residual: self.residual_ema,
            novelty: self.novelty_ema,
            drift: self.drift_ema,
            temporal_consistency: self.consistency_ema,
            verdict: self.last_verdict,
            cycle: observation.cycle,
            latent_hash: latent_hash(&z),
        }
    }

    /// The daemon already encoded and scored this observation in step().
    /// Only the action-conditioned head differs between alternatives.
    pub(crate) fn forecast_for_tick(
        &self,
        observational: JepaPrediction,
        candidates: &[&str],
    ) -> Option<JepaWorldForecast> {
        if !observational.verdict.is_usable()
            || observational.cycle != self.last_success_cycle
            || observational.kind != PredictionKind::Observational
            || candidates.is_empty()
        {
            return None;
        }
        let z = self.last_z?;
        let interventional = candidates
            .iter()
            .copied()
            .filter(|candidate| {
                !candidate.is_empty()
                    && *candidate != "noop"
                    && candidate.chars().take(49).count() <= 48
            })
            .take(8)
            .map(|candidate| {
                let prediction = JepaPrediction {
                    kind: PredictionKind::Interventional,
                    candidate: candidate.to_owned(),
                    z_hat: self.predict_latent(&z, candidate, observational.horizon),
                    ..observational.clone()
                };
                (candidate.to_owned(), prediction)
            })
            .collect();
        Some(JepaWorldForecast {
            cycle: observational.cycle,
            observational,
            interventional,
        })
    }

    pub fn counterfactuals(
        &self,
        observation: JepaObservation,
        candidates: &[&str],
    ) -> JepaWorldForecast {
        let observational = self.predict_only(
            observation,
            "noop",
            PredictionKind::Observational,
            self.horizon,
        );
        let interventional = candidates
            .iter()
            .filter(|candidate| !candidate.is_empty() && **candidate != "noop")
            .take(8)
            .map(|candidate| {
                (
                    (*candidate).to_string(),
                    self.predict_only(
                        observation,
                        candidate,
                        PredictionKind::Interventional,
                        self.horizon,
                    ),
                )
            })
            .collect();
        JepaWorldForecast {
            cycle: observation.cycle,
            observational,
            interventional,
        }
    }

    fn predict_latent(
        &self,
        z: &[f64; LATENT_DIM],
        candidate: &str,
        horizon: u8,
    ) -> [f64; LATENT_DIM] {
        let input = Self::predictor_input(z, candidate, horizon);
        self.predictor_out.apply(&self.predictor.apply(&input))
    }

    fn predictor_input(z: &[f64; LATENT_DIM], candidate: &str, horizon: u8) -> [f64; PREDICTOR_IN] {
        let mut input = [0.0; PREDICTOR_IN];
        input[..LATENT_DIM].copy_from_slice(z);
        let action = action_embed(candidate);
        input[LATENT_DIM] = action[0];
        input[LATENT_DIM + 1] = action[1];
        let h = (horizon as f64 / 8.0).clamp(0.0, 1.0);
        input[LATENT_DIM + 2] = h;
        input[LATENT_DIM + 3] = h * h;
        input
    }

    fn settle_pending(&mut self, features: &[f64; FEATURE_DIM], cycle: u64) {
        // One issue per cycle, at most MAX_HORIZON live origins. A late
        // observation is not the label for an earlier horizon.
        self.pending.retain(|p| p.due >= cycle);
        let mut target = None;
        while let Some(index) = self.pending.iter().position(|p| p.due == cycle) {
            let p = self.pending.swap_remove(index);
            let observed = target.get_or_insert_with(|| self.target.apply(features));
            self.source_has_label = true;
            let residual = l2(&p.predicted, observed).min(2.0) / 2.0;
            self.residual_ema = ema(self.residual_ema, residual);
            self.consistency_ema = ema(self.consistency_ema, 1.0 - residual);

            // Backpropagate through the original activations before changing
            // either map. The EMA target is a label, never the training input.
            let mut grad = [0.0; LATENT_DIM];
            for (i, g) in grad.iter_mut().enumerate() {
                let y = p.predicted[i];
                *g = (y - observed[i]).clamp(-1.0, 1.0) * (1.0 - y * y);
            }
            let backprop = |map: &LinearMap, output: &[f64; LATENT_DIM], input: &[f64]| {
                let mut result = [0.0; LATENT_DIM];
                for (j, g) in result.iter_mut().enumerate() {
                    let acc: f64 = output
                        .iter()
                        .enumerate()
                        .map(|(i, v)| v * map.w[i * map.cols + j])
                        .sum();
                    *g = (acc * (1.0 - input[j] * input[j])).clamp(-1.0, 1.0);
                }
                result
            };
            let grad_h = backprop(&self.predictor_out, &grad, &p.hidden);
            let grad_z = backprop(&self.predictor, &grad_h, &p.input);
            self.predictor_out.sgd(&p.hidden, &grad, LEARN_RATE);
            self.predictor.sgd(&p.input, &grad_h, LEARN_RATE);
            self.context.sgd(&p.features, &grad_z, LEARN_RATE * 0.25);
            self.target.ema_from(&self.context, EMA_TAU);
        }
    }
    pub fn to_bytes(&self) -> Result<Vec<u8>, &'static str> {
        let bytes = serde_json::to_vec(self).map_err(|_| "jepa-serialize")?;
        if bytes.len() > MAX_PERSISTED_BYTES {
            return Err("jepa-too-large");
        }
        Ok(bytes)
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self, &'static str> {
        if bytes.len() > MAX_PERSISTED_BYTES {
            return Err("jepa-too-large");
        }
        let runtime: Self = serde_json::from_slice(bytes).map_err(|_| "jepa-parse")?;
        runtime.validate()?;
        Ok(runtime)
    }

    pub(crate) fn validate(&self) -> Result<(), &'static str> {
        if self.schema != JEPA_SCHEMA
            || !HORIZONS.contains(&self.horizon)
            || self.context.cols != FEATURE_DIM
            || self.target.cols != FEATURE_DIM
            || self.predictor.cols != PREDICTOR_IN
            || self.predictor_out.cols != LATENT_DIM
        {
            return Err("jepa-generation-incompatible");
        }
        if !self.context.is_finite()
            || !self.target.is_finite()
            || !self.predictor.is_finite()
            || !self.predictor_out.is_finite()
            || [
                self.residual_ema,
                self.novelty_ema,
                self.drift_ema,
                self.consistency_ema,
            ]
            .iter()
            .any(|v| !v.is_finite())
        {
            return Err("jepa-corrupt");
        }
        Ok(())
    }
}

fn action_embed(candidate: &str) -> [f64; ACTION_DIM] {
    if candidate.is_empty() || candidate == "noop" {
        return [0.0, 0.0];
    }
    let hash = fnv1a64(candidate.as_bytes());
    let a = ((hash % 1000) as f64 / 1000.0) * 2.0 - 1.0;
    let b = (((hash / 1000) % 1000) as f64 / 1000.0) * 2.0 - 1.0;
    [a, b]
}

fn latent_hash(z: &[f64; LATENT_DIM]) -> u64 {
    let mut bytes = [0u8; LATENT_DIM * 2];
    for (i, value) in z.iter().enumerate() {
        let q = (value.clamp(-1.0, 1.0) * 32767.0).round() as i16;
        bytes[i * 2] = q.to_le_bytes()[0];
        bytes[i * 2 + 1] = q.to_le_bytes()[1];
    }
    fnv1a64(&bytes)
}

fn l2(a: &[f64; LATENT_DIM], b: &[f64; LATENT_DIM]) -> f64 {
    a.iter()
        .zip(b.iter())
        .map(|(x, y)| (x - y) * (x - y))
        .sum::<f64>()
        .sqrt()
}

fn ema(prev: f64, sample: f64) -> f64 {
    if !sample.is_finite() {
        return prev;
    }
    0.90 * prev + 0.10 * sample.clamp(0.0, 1.0)
}

fn unit(value: f64) -> f64 {
    if !value.is_finite() {
        0.0
    } else {
        value.clamp(0.0, 1.0)
    }
}

fn tanh_sat(x: f64) -> f64 {
    if !x.is_finite() {
        0.0
    } else {
        x.clamp(-8.0, 8.0).tanh()
    }
}

fn clamp_w(value: f64) -> f64 {
    if !value.is_finite() {
        0.0
    } else {
        value.clamp(-WEIGHT_CLAMP, WEIGHT_CLAMP)
    }
}

fn fnv1a64(data: &[u8]) -> u64 {
    let mut hash = 0xcbf29ce484222325;
    for byte in data {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;

    fn obs(cycle: u64, pressure: f64) -> JepaObservation {
        JepaObservation {
            cycle,
            unix_ms: 1_000 + cycle * 2_000,
            pressure,
            memory: pressure,
            cpu: 0.2,
            qos: 0.9,
            temporal: ((cycle % 8) as f64) / 8.0,
            ..JepaObservation::default()
        }
    }

    #[test]
    fn nan_observation_abstains() {
        let mut runtime = JepaRuntime::new();
        let mut bad = obs(1, 0.2);
        bad.pressure = f64::NAN;
        let prediction = runtime.step(bad, "noop", PredictionKind::Observational);
        assert_eq!(prediction.verdict, JepaVerdict::Abstain);
        assert_eq!(prediction.confidence, 0.0);
    }

    #[test]
    fn backwards_timestamp_abstains() {
        let mut runtime = JepaRuntime::new();
        let _ = runtime.step(obs(2, 0.2), "noop", PredictionKind::Observational);
        let prediction = runtime.step(obs(1, 0.2), "noop", PredictionKind::Observational);
        assert_eq!(prediction.verdict, JepaVerdict::Abstain);
    }

    #[test]
    fn one_pass_forecast_agrees_with_standalone_query() {
        let mut model = JepaRuntime::new();
        for cycle in 1..=6 {
            model.step(obs(cycle, 0.1), "noop", PredictionKind::Observational);
        }
        let observation = obs(7, 0.2);
        let prediction = model.step(observation, "noop", PredictionKind::Observational);
        let arms = ["noop", "throttle:idle", "boost:action"];
        let actual = model.forecast_for_tick(prediction, &arms).unwrap();
        let expected = model.counterfactuals(observation, &arms);
        assert_eq!(actual.observational, expected.observational);
        assert_eq!(actual.interventional, expected.interventional);
    }

    #[test]
    fn observational_and_interventional_are_distinct() {
        let mut runtime = JepaRuntime::new();
        for cycle in 1..=12 {
            let _ = runtime.step(obs(cycle, 0.3), "noop", PredictionKind::Observational);
        }
        let bundle = runtime.counterfactuals(obs(13, 0.3), &["throttle:noise"]);
        assert_eq!(bundle.observational.kind, PredictionKind::Observational);
        assert_eq!(
            bundle.interventional[0].1.kind,
            PredictionKind::Interventional
        );
        assert_ne!(bundle.observational.z_hat, bundle.interventional[0].1.z_hat);
    }

    #[test]
    fn long_horizon_is_not_ready_before_the_first_exact_label() {
        let mut model = JepaRuntime::new();
        model.set_horizon(8);
        for cycle in 1..=8 {
            let prediction = model.step(obs(cycle, 0.2), "noop", PredictionKind::Observational);
            assert_eq!(prediction.verdict, JepaVerdict::Unknown);
        }
        let first = model.step(obs(9, 0.2), "noop", PredictionKind::Observational);
        assert_eq!(first.verdict, JepaVerdict::Ready);
        model.set_generation(1);
        assert!(!model.source_has_label);
        assert!(model.pending.is_empty());
    }

    #[test]
    fn horizon_two_trains_on_issuer_not_intermediate_observation() {
        let mut first = JepaRuntime::new();
        first.set_horizon(2);
        let initial = first.encoder_hash();
        first.step(obs(1, 0.1), "noop", PredictionKind::Observational);
        let mut second = first.clone();
        first.step(obs(2, 0.2), "noop", PredictionKind::Observational);
        second.step(obs(2, 0.9), "noop", PredictionKind::Observational);
        for model in [&mut first, &mut second] {
            model.step(obs(3, 0.7), "noop", PredictionKind::Observational);
        }
        assert_ne!(first.encoder_hash(), initial);
        assert_eq!(first.encoder_hash(), second.encoder_hash());
        assert_eq!(first.predictor.w, second.predictor.w);
        assert_eq!(first.predictor_out.w, second.predictor_out.w);
    }

    #[test]
    fn late_duplicate_and_imagined_samples_do_not_supply_labels() {
        let mut model = JepaRuntime::new();
        model.set_horizon(2);
        let initial = model.encoder_hash();
        model.step(obs(1, 0.1), "noop", PredictionKind::Observational);
        model.step(obs(4, 0.9), "noop", PredictionKind::Observational);
        assert_eq!(model.encoder_hash(), initial);
        let duplicate = model.step(obs(4, 0.1), "noop", PredictionKind::Observational);
        assert!(!duplicate.verdict.is_usable());
        model.censor_observation_gap();
        model.step(obs(5, 0.5), "boost", PredictionKind::Interventional);
        model.step(obs(7, 0.7), "noop", PredictionKind::Observational);
        assert_eq!(model.encoder_hash(), initial);
        assert_eq!(model.pending.len(), 1);
        let restored = JepaRuntime::from_bytes(&model.to_bytes().unwrap()).unwrap();
        assert!(restored.pending.is_empty());
    }

    #[test]
    fn truncated_target_or_predictor_is_not_a_valid_checkpoint() {
        for target in [true, false] {
            let mut model = JepaRuntime::new();
            if target {
                model.target.w.pop();
            } else {
                model.predictor.w.pop();
            }
            assert!(JepaRuntime::from_bytes(&model.to_bytes().unwrap()).is_err());
            assert!(!model
                .step(obs(1, 0.1), "noop", PredictionKind::Observational)
                .verdict
                .is_usable());
        }
    }

    #[test]
    fn stale_gap_clears_pending_and_does_not_learn_from_it() {
        let mut runtime = JepaRuntime::new();
        let _ = runtime.step(obs(1, 0.2), "noop", PredictionKind::Observational);
        let before = runtime.encoder_hash();
        let prediction = runtime.step(obs(20, 0.9), "noop", PredictionKind::Observational);
        assert_eq!(prediction.verdict, JepaVerdict::Stale);
        assert_eq!(runtime.encoder_hash(), before);
        let next = runtime.step(obs(21, 0.3), "noop", PredictionKind::Observational);
        assert_ne!(next.verdict, JepaVerdict::Stale);
    }

    #[test]
    fn corrupt_weights_fail_closed_on_step() {
        let mut runtime = JepaRuntime::new();
        runtime.context.w[0] = f64::NAN;
        let prediction = runtime.step(obs(1, 0.2), "noop", PredictionKind::Observational);
        assert_eq!(prediction.verdict, JepaVerdict::Abstain);
        assert_eq!(prediction.confidence, 0.0);
    }

    #[test]
    fn roundtrip_preserves_encoder_hash() {
        let mut runtime = JepaRuntime::new();
        for cycle in 1..=6 {
            let _ = runtime.step(obs(cycle, 0.25), "noop", PredictionKind::Observational);
        }
        let restored = JepaRuntime::from_bytes(&runtime.to_bytes().unwrap()).unwrap();
        assert_eq!(restored.encoder_hash(), runtime.encoder_hash());
    }

    #[test]
    fn integrity_explicit_epoch_reset_preserves_weights_not_old_windows() {
        let mut runtime = JepaRuntime::new();
        for cycle in 100..110 {
            runtime.step(obs(cycle, 0.3), "noop", PredictionKind::Observational);
        }
        let mut restored = JepaRuntime::from_bytes(&runtime.to_bytes().unwrap()).unwrap();
        let hash = restored.encoder_hash();
        let mut fresh = obs(1, 0.3);
        fresh.unix_ms = 1_000_000;
        assert_eq!(
            restored
                .step(fresh, "noop", PredictionKind::Observational)
                .verdict,
            JepaVerdict::Abstain
        );
        restored.begin_daemon_epoch();
        assert!(!restored.status().ood);
        assert_eq!(restored.encoder_hash(), hash);
        assert_eq!(restored.pending.len(), 0);
        assert!(restored.last_latent().is_none());
        restored.step(fresh, "noop", PredictionKind::Observational);
        assert_eq!(restored.last_cycle, 1);
        assert_eq!(
            restored.last_success_cycle, 0,
            "historical ticks do not bypass source warmup"
        );
        for cycle in 2..=6 {
            let mut next = obs(cycle, 0.3);
            next.unix_ms = fresh.unix_ms + cycle * 1000;
            restored.step(next, "noop", PredictionKind::Observational);
        }
        assert_eq!(restored.last_success_cycle, 6);
        let backwards = obs(0, 0.3);
        assert_eq!(
            restored
                .step(backwards, "noop", PredictionKind::Observational)
                .verdict,
            JepaVerdict::Abstain
        );
    }

    #[test]
    fn schema_one_is_refused() {
        let bytes = JepaRuntime::new().to_bytes().unwrap();
        let json = String::from_utf8(bytes).unwrap();
        let poisoned = json.replace("\"schema\":2", "\"schema\":1");
        assert_eq!(
            JepaRuntime::from_bytes(poisoned.as_bytes()).unwrap_err(),
            "jepa-generation-incompatible"
        );
    }
}

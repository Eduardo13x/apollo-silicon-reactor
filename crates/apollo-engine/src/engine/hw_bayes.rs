//! Gaussian Naive Bayes con features de hardware ARM64.
//!
//! Training labels must come from sources independent of this classifier.
//!
//!   log P(workload | hw) ∝ log P(workload)
//!                         + Σᵢ log P(featureᵢ | workload)
//!
//! Features continuas → distribución Gaussiana por (workload, feature).
//! Update online via algoritmo de Welford (O(1), sin buffer de historia).
//! The JSON representation includes the measurement schema version.
use serde::{Deserialize, Serialize};
use std::f64::consts::PI;

use crate::engine::user_profile::WorkloadType;

// ─── Workloads como índice ────────────────────────────────────────────────────

const N_WL: usize = 8;

const WL_ORDER: [WorkloadType; N_WL] = [
    WorkloadType::Coding,
    WorkloadType::VideoCall,
    WorkloadType::MediaPlayback,
    WorkloadType::VideoEdit,
    WorkloadType::OfficeWork,
    WorkloadType::CommandLine,
    WorkloadType::Idle,
    WorkloadType::General,
];

fn wl_idx(wl: WorkloadType) -> usize {
    WL_ORDER.iter().position(|w| *w == wl).unwrap_or(N_WL - 1)
}

// ─── Features de hardware ─────────────────────────────────────────────────────

const N_FEAT: usize = 3;

const F_THROUGHPUT: usize = 0;
const F_JITTER: usize = 1;
const F_CACHE: usize = 2;
const MIN_LOCAL_SAMPLES: u64 = 4;
const MEASUREMENT_SCHEMA: u8 = 2;
pub struct HwFeatures {
    pub throughput_mips: f64,
    pub jitter_us: f64,
    pub cache_latency_us: f64,
}

impl HwFeatures {
    pub fn is_valid(&self) -> bool {
        self.as_array()
            .into_iter()
            .all(|v| v.is_finite() && v <= u64::MAX as f64)
            && self.throughput_mips > 0.0
            && self.cache_latency_us > 0.0
            && self.jitter_us >= 0.0
    }
    fn as_array(&self) -> [f64; N_FEAT] {
        [self.throughput_mips, self.jitter_us, self.cache_latency_us]
    }
}

// ─── Parámetros Gaussianos con update online (Welford) ───────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GaussianParams {
    /// Media corriente (Welford).
    pub mean: f64,
    /// Suma de cuadrados de diferencias (Welford M2).
    m2: f64,
    /// Número de observaciones vistas.
    pub count: u64,
    /// Varianza mínima para evitar división por cero y overfitting.
    min_var: f64,
}

impl GaussianParams {
    fn new() -> Self {
        Self {
            mean: 0.0,
            m2: 0.0,
            count: 0,
            min_var: 1.0,
        }
    }
    /// Varianza estimada de la distribución.
    pub fn variance(&self) -> f64 {
        if self.count < 2 {
            self.m2.max(self.min_var)
        } else {
            (self.m2 / (self.count - 1) as f64).max(self.min_var)
        }
    }

    /// Update online: O(1), sin guardar historia.
    /// Algoritmo de Welford — numéricamente estable.
    pub fn update(&mut self, x: f64) {
        self.count += 1;
        let delta = x - self.mean;
        self.mean += delta / self.count as f64;
        let delta2 = x - self.mean;
        self.m2 += delta * delta2;
        // Keep repeated, quantized measurements from collapsing the variance.
        self.min_var = (self.mean.abs() * 0.05).max(1.0).powi(2);
    }
    /// Log-likelihood: log P(x | esta distribución Gaussiana).
    /// log N(x; μ, σ²) = -0.5 * (x-μ)²/σ² - 0.5 * log(2πσ²)
    pub fn log_likelihood(&self, x: f64) -> f64 {
        let var = self.variance();
        let diff = x - self.mean;
        -0.5 * (diff * diff / var) - 0.5 * (2.0 * PI * var).ln()
    }
}

// ─── Clasificador ─────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HwBayesClassifier {
    measurement_schema: u8,
    /// params[workload_idx][feature_idx] = distribución Gaussiana.
    params: [[GaussianParams; N_FEAT]; N_WL],
    /// Conteo de observaciones por workload (para prior).
    prior_counts: [u64; N_WL],
}

impl HwBayesClassifier {
    pub fn new() -> Self {
        Self {
            measurement_schema: MEASUREMENT_SCHEMA,
            params: std::array::from_fn(|_| std::array::from_fn(|_| GaussianParams::new())),
            prior_counts: [0; N_WL],
        }
    }

    fn ready(&self) -> bool {
        self.prior_counts
            .iter()
            .filter(|&&n| n >= MIN_LOCAL_SAMPLES)
            .count()
            >= 2
    }
    /// Calcula log P(workload | hw_features) para todos los workloads.
    ///
    /// Retorna (WorkloadType, log_posterior) en el orden de WL_ORDER.
    pub fn log_posteriors(&self, features: &HwFeatures) -> [(WorkloadType, f64); N_WL] {
        if !features.is_valid() || !self.ready() {
            // Uniform distribution is not a vote. classify() explicitly abstains.
            return WL_ORDER.map(|wl| (wl, -(N_WL as f64).ln()));
        }
        let feat = features.as_array();
        let total_prior: f64 = self.prior_counts.iter().sum::<u64>() as f64;

        let mut result = [(WorkloadType::General, 0.0f64); N_WL];

        for (wi, wl) in WL_ORDER.iter().enumerate() {
            if self.prior_counts[wi] < MIN_LOCAL_SAMPLES {
                result[wi] = (*wl, f64::NEG_INFINITY);
                continue;
            }
            // log prior: log P(workload)
            let log_prior =
                ((self.prior_counts[wi] as f64 + 1.0) / (total_prior + N_WL as f64)).ln();

            // log likelihood: Σ log P(featureᵢ | workload) — Naive Bayes (features independientes)
            let log_lik: f64 = feat
                .iter()
                .enumerate()
                .map(|(fi, &x)| self.params[wi][fi].log_likelihood(x))
                .sum();

            result[wi] = (*wl, log_prior + log_lik);
        }

        result
    }

    /// Clasifica y retorna el workload más probable + probabilidad normalizada.
    ///
    /// Normalización via log-sum-exp para estabilidad numérica.
    pub fn classify(&self, features: &HwFeatures) -> (WorkloadType, f64) {
        if !features.is_valid() || !self.ready() {
            return (WorkloadType::General, 0.0);
        }
        let posts = self.log_posteriors(features);
        // Log-sum-exp trick: max para estabilidad
        let max_log = posts
            .iter()
            .map(|(_, lp)| *lp)
            .fold(f64::NEG_INFINITY, f64::max);
        let sum_exp: f64 = posts.iter().map(|(_, lp)| (lp - max_log).exp()).sum();

        let (best_wl, best_log) = posts
            .iter()
            .max_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal))
            .copied()
            .unwrap_or((WorkloadType::General, max_log));

        let probability = ((best_log - max_log).exp() / sum_exp).clamp(0.0, 1.0);

        (best_wl, probability)
    }

    /// Entrena con una observación etiquetada.
    ///
    /// Llamar cuando Apollo tiene alta confianza en el workload actual
    /// (ej: foreground app conocida + confidence > 0.70).
    /// Esto mejora el clasificador continuamente en background.
    pub fn observe(&mut self, features: &HwFeatures, workload: WorkloadType) {
        if !features.is_valid() {
            return;
        }
        let wi = wl_idx(workload);
        if WL_ORDER[wi] != workload {
            return;
        }
        let feat = features.as_array();

        for (fi, &x) in feat.iter().enumerate() {
            self.params[wi][fi].update(x);
        }
        self.prior_counts[wi] += 1;
    }

    /// Serializa los parámetros aprendidos para persistencia en disco.
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }

    /// Restaura parámetros aprendidos desde disco.
    /// Si el JSON es inválido, retorna un clasificador nuevo (no falla).
    pub fn from_json(json: &str) -> Self {
        // Legacy parameters mix ten fabricated samples with observations from
        // an incompatible probe. Do not count those as local measurements.
        serde_json::from_str::<Self>(json)
            .ok()
            .filter(|m| {
                m.measurement_schema == MEASUREMENT_SCHEMA
                    && m.prior_counts.iter().zip(&m.params).all(|(&count, row)| {
                        count <= u64::MAX / (N_WL as u64 + 1)
                            && row.iter().all(|p| {
                                p.count == count
                                    && p.mean.is_finite()
                                    && p.m2.is_finite()
                                    && p.m2 >= 0.0
                                    && p.min_var.is_finite()
                                    && p.min_var >= 1.0
                            })
                    })
            })
            .unwrap_or_default()
    }
    /// Diagnóstico: muestra qué aprendió el modelo de cada workload.
    pub fn summary(&self) -> Vec<WorkloadSummary> {
        WL_ORDER
            .iter()
            .enumerate()
            .map(|(wi, wl)| WorkloadSummary {
                workload: *wl,
                observations: self.prior_counts[wi],
                throughput_mean: self.params[wi][F_THROUGHPUT].mean,
                throughput_std: self.params[wi][F_THROUGHPUT].variance().sqrt(),
                jitter_mean: self.params[wi][F_JITTER].mean,
                cache_mean: self.params[wi][F_CACHE].mean,
            })
            .collect()
    }
}

#[derive(Debug)]
pub struct WorkloadSummary {
    pub workload: WorkloadType,
    pub observations: u64,
    pub throughput_mean: f64,
    pub throughput_std: f64,
    pub jitter_mean: f64,
    pub cache_mean: f64,
}

impl Default for HwBayesClassifier {
    fn default() -> Self {
        Self::new()
    }
}

// ─── Tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cold_classifier_has_no_synthetic_votes_and_uses_local_labels() {
        let mut clf = HwBayesClassifier::new();
        assert!(clf.summary().iter().all(|w| w.observations == 0));
        let fast = HwFeatures {
            throughput_mips: 2500.0,
            jitter_us: 0.0,
            cache_latency_us: 900.0,
        };
        let slow = HwFeatures {
            throughput_mips: 200.0,
            jitter_us: 30.0,
            cache_latency_us: 8100.0,
        };
        let invalid = HwFeatures {
            jitter_us: f64::NAN,
            ..fast
        };
        clf.observe(&invalid, WorkloadType::Idle);
        assert_eq!(clf.classify(&fast).1, 0.0);
        for _ in 0..MIN_LOCAL_SAMPLES {
            clf.observe(&fast, WorkloadType::Idle);
        }
        assert_eq!(clf.classify(&fast).1, 0.0);
        for _ in 0..MIN_LOCAL_SAMPLES {
            clf.observe(&slow, WorkloadType::Coding);
        }
        assert_eq!(clf.classify(&fast).0, WorkloadType::Idle);
        assert_eq!(clf.classify(&slow).0, WorkloadType::Coding);
        assert_eq!(clf.classify(&invalid).1, 0.0);
        assert_eq!(
            clf.prior_counts[wl_idx(WorkloadType::Idle)],
            MIN_LOCAL_SAMPLES
        );
        let mut legacy = serde_json::to_value(&clf).unwrap();
        legacy.as_object_mut().unwrap().remove("measurement_schema");
        assert_eq!(
            HwBayesClassifier::from_json(&legacy.to_string())
                .classify(&fast)
                .1,
            0.0
        );
    }

    #[test]
    fn online_learning_updates_params() {
        let mut clf = HwBayesClassifier::new();

        // Entrenar con 20 observaciones de Idle con throughput muy bajo
        for _ in 0..20 {
            clf.observe(
                &HwFeatures {
                    throughput_mips: 100.0,
                    jitter_us: 5.0,
                    cache_latency_us: 2_100.0,
                },
                WorkloadType::Idle,
            );
        }

        let idle_idx = wl_idx(WorkloadType::Idle);
        let learned_mean = clf.params[idle_idx][F_THROUGHPUT].mean;
        println!("Idle throughput mean after 20 obs: {learned_mean:.1}");

        assert_eq!(learned_mean, 100.0);
        assert_eq!(clf.prior_counts[idle_idx], 20);
    }
    #[test]
    fn log_sum_exp_sums_to_one() {
        let clf = HwBayesClassifier::new();
        let hw = HwFeatures {
            throughput_mips: 600.0,
            jitter_us: 50.0,
            cache_latency_us: 6_500.0,
        };
        let posts = clf.log_posteriors(&hw);

        let max_log = posts
            .iter()
            .map(|(_, lp)| *lp)
            .fold(f64::NEG_INFINITY, f64::max);
        let sum: f64 = posts.iter().map(|(_, lp)| (lp - max_log).exp()).sum();
        let probs: Vec<f64> = posts
            .iter()
            .map(|(_, lp)| (lp - max_log).exp() / sum)
            .collect();

        let total: f64 = probs.iter().sum();
        println!(
            "Probabilidades normalizadas: {:?}",
            probs.iter().map(|p| format!("{p:.3}")).collect::<Vec<_>>()
        );
        assert!(
            (total - 1.0).abs() < 1e-9,
            "probabilidades deben sumar 1, sum={total}"
        );
    }

    #[test]
    fn persistence_roundtrip() {
        let mut clf = HwBayesClassifier::new();
        clf.observe(
            &HwFeatures {
                throughput_mips: 900.0,
                jitter_us: 40.0,
                cache_latency_us: 7_800.0,
            },
            WorkloadType::Coding,
        );

        let json = clf.to_json();
        let restored = HwBayesClassifier::from_json(&json);

        let coding_idx = wl_idx(WorkloadType::Coding);
        assert_eq!(
            clf.prior_counts[coding_idx], restored.prior_counts[coding_idx],
            "prior_counts deben sobrevivir la serialización"
        );
        assert!(
            (clf.params[coding_idx][F_THROUGHPUT].mean
                - restored.params[coding_idx][F_THROUGHPUT].mean)
                .abs()
                < 1e-10
        );
    }
}

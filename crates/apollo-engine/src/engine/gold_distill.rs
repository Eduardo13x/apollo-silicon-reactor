//! Offline Gold distill: compose labels in code after an episode closes.
//!
//! This module never calls the network, never actuates, and never moves AIS.
//! A cloud labeler is optional. Missing or unused judgments fail closed:
//! leave Gold and quality unchanged. Unplugging the provider falls back to
//! [`local_features`] — the same compose-in-code surface, no HTTP.
//! The daemon keeps actuating.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// Ignore a Choice/Score whose mass is too flat to use.
pub const CONFIDENCE_USE: f64 = 0.35;
/// Noul near 0.5 is a tie, not a medium-strength yes.
pub const NOUL_TIE: f64 = 0.15;
/// High confound: do not admit the episode as Gold.
pub const CONFOUND_BLOCK: f64 = 0.65;
/// World-model imagination abstains below this family prior.
pub const TICK_ABSTAIN: f64 = 0.40;
/// Smallest magnitude the medallion already calls an objective effect.
/// A closed window at least this large is a measurement, not a tie.
const LOUD_EFFECT: f64 = 0.003;
const MIN_PRIOR_N: u32 = 3;
const MAX_PRIOR_FAMILIES: usize = 32;

const REGIME_IDLE: &str = "idle";
const REGIME_MEDIA: &str = "media";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct DistillEpisodeState {
    pub action_key: String,
    pub target: String,
    pub foreground: String,
    pub matcher_who: String,
    pub matcher_kind: String,
    pub matcher_lane: String,
    pub expected_utility: Option<f64>,
    pub measured_utility: Option<f64>,
    pub memory_pressure: f64,
    pub ram_occupancy: f64,
    pub compressor_occupancy: f64,
    pub swap_bytes: u64,
    pub media_active: bool,
    pub target_present_after: Option<bool>,
    pub confounder_count: u8,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct GoldDistillFeatures {
    pub regime: String,
    pub regime_confidence: f64,
    pub target_visible: f64,
    pub outcome_confounded: f64,
    pub ux_visible: f64,
    pub ux_confidence: f64,
    pub who_agrees: f64,
    /// The empirical window carried a finite effect. This is not agreement,
    /// confound, or a UX score, and it does not scale the measured quality.
    pub measurement_loud: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DistillDecision {
    pub admit_gold: bool,
    pub quality_scale: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
struct FamilyPrior {
    confound_ema: f64,
    scale_ema: f64,
    n: u32,
}

/// Per-family memory of distilled judgments. Tick advice only: never a veto
/// and never an actuator. Immature families return 1.0.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct DistillPrior {
    family: BTreeMap<String, FamilyPrior>,
}

impl GoldDistillFeatures {
    pub fn unused() -> Self {
        Self {
            regime: String::new(),
            regime_confidence: 0.0,
            target_visible: 0.50,
            outcome_confounded: 0.50,
            ux_visible: 1.0,
            ux_confidence: 0.0,
            who_agrees: 0.50,
            measurement_loud: false,
        }
    }

    pub fn decision(&self) -> DistillDecision {
        if used_noul(self.outcome_confounded) && self.outcome_confounded >= CONFOUND_BLOCK {
            return DistillDecision {
                admit_gold: false,
                quality_scale: 0.0,
            };
        }
        let mut scale = 1.0;
        if used_noul(self.target_visible) {
            scale *= self.target_visible.clamp(0.0, 1.0);
        }
        if used_noul(self.outcome_confounded) {
            scale *= (1.0 - self.outcome_confounded.clamp(0.0, 1.0)).clamp(0.0, 1.0);
        }
        if self.ux_confidence >= CONFIDENCE_USE && self.ux_visible.is_finite() {
            scale *= (self.ux_visible / 2.0).clamp(0.0, 1.0);
        }
        if used_noul(self.who_agrees) {
            scale *= 0.50 + 0.50 * self.who_agrees.clamp(0.0, 1.0);
        }
        DistillDecision {
            admit_gold: true,
            quality_scale: scale.clamp(0.0, 1.0),
        }
    }

    /// Unused judgments must not train: they are a tie, not a teacher.
    pub fn is_unused(&self) -> bool {
        !self.measurement_loud
            && !used_noul(self.target_visible)
            && !used_noul(self.outcome_confounded)
            && self.ux_confidence < CONFIDENCE_USE
            && !used_noul(self.who_agrees)
    }
}

fn used_noul(value: f64) -> bool {
    value.is_finite() && (value - 0.5).abs() >= NOUL_TIE
}

pub fn family_of(action_key: &str) -> &str {
    action_key
        .split_once(':')
        .map(|(family, _)| family)
        .unwrap_or(action_key)
}

pub fn idle_qos_should_block_gold(action_key: &str, regime: &str) -> bool {
    regime == REGIME_IDLE && action_key.starts_with("interaction_qos")
}

/// On-box analog of a System-One label. Unused unless the episode itself is
/// loud. Never calls the network. Compose the result with [`GoldDistillFeatures::decision`].
pub fn local_features(state: &DistillEpisodeState) -> GoldDistillFeatures {
    let mut features = GoldDistillFeatures::unused();
    if state.media_active {
        features.regime = REGIME_MEDIA.to_string();
        features.regime_confidence = 0.80;
        features.ux_visible = 0.20;
        features.ux_confidence = 0.70;
    } else if state.memory_pressure < 0.35
        && state.ram_occupancy < 0.55
        && state.swap_bytes == 0
        && !state.media_active
    {
        features.regime = REGIME_IDLE.to_string();
        features.regime_confidence = 0.70;
    }
    match state.target_present_after {
        Some(true) => features.target_visible = 0.85,
        Some(false) => features.target_visible = 0.12,
        None => {}
    }
    if state.confounder_count >= 2 {
        features.outcome_confounded = 0.82;
    } else if state.confounder_count == 0 && state.target_present_after == Some(true) {
        features.outcome_confounded = 0.18;
    }
    if !state.foreground.is_empty() && !state.target.is_empty() {
        let agrees = names_agree(&state.foreground, &state.target)
            || names_agree(&state.matcher_who, &state.target);
        features.who_agrees = if agrees { 0.88 } else { 0.12 };
    }
    features.measurement_loud = state
        .measured_utility
        .is_some_and(|utility| utility.is_finite() && utility.abs() + f64::EPSILON >= LOUD_EFFECT);
    features
}

fn names_agree(left: &str, right: &str) -> bool {
    if left.is_empty() || right.is_empty() {
        return false;
    }
    let left = left.to_ascii_lowercase();
    let right = right.to_ascii_lowercase();
    left == right || left.contains(&right) || right.contains(&left)
}

impl DistillPrior {
    pub fn observe(&mut self, action_key: &str, features: &GoldDistillFeatures) {
        let decision = features.decision();
        let family = family_of(action_key).to_string();
        if family.is_empty() {
            return;
        }
        let entry = self.family.entry(family).or_default();
        let alpha = if entry.n == 0 { 1.0 } else { 0.20 };
        if used_noul(features.outcome_confounded) {
            entry.confound_ema =
                alpha * features.outcome_confounded + (1.0 - alpha) * entry.confound_ema;
        }
        let scale = if decision.admit_gold {
            decision.quality_scale
        } else {
            0.25
        };
        entry.scale_ema = alpha * scale + (1.0 - alpha) * entry.scale_ema;
        entry.n = entry.n.saturating_add(1).min(64);
        if self.family.len() > MAX_PRIOR_FAMILIES {
            if let Some(stale) = self
                .family
                .iter()
                .min_by_key(|(_, prior)| prior.n)
                .map(|(key, _)| key.clone())
            {
                self.family.remove(&stale);
            }
        }
    }

    /// Scale in [0.25, 1.0]. Unknown or immature families stay 1.0.
    /// Never a hard veto — callers abstain imagination below [`TICK_ABSTAIN`].
    pub fn tick_scale(&self, action_key: &str) -> f64 {
        let Some(entry) = self.family.get(family_of(action_key)) else {
            return 1.0;
        };
        if entry.n < MIN_PRIOR_N {
            return 1.0;
        }
        let mut scale = entry.scale_ema.clamp(0.25, 1.0);
        if used_noul(entry.confound_ema) && entry.confound_ema >= CONFOUND_BLOCK {
            scale = scale.min(0.25);
        }
        scale
    }

    pub fn family_count(&self) -> usize {
        self.family.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn production_half(src: &str) -> &str {
        src.split("#[cfg(test)]").next().unwrap_or(src)
    }

    #[test]
    fn production_does_not_actuate_or_name_a_provider() {
        let production = production_half(include_str!("gold_distill.rs"));
        assert!(!production.contains("MutationAuthority"));
        assert!(!production.contains("execute_actions"));
        assert!(!production.contains("RootAction"));
        assert!(!production.contains("Jevlike"));
        assert!(!production.contains("jevlike"));
        assert!(!production.contains("jev-latest"));
        assert!(!production.contains("api.typesafe.ai"));
    }

    #[test]
    fn confound_blocks_gold() {
        let features = GoldDistillFeatures {
            regime: "occupancy-model".to_string(),
            regime_confidence: 0.74,
            target_visible: 0.08,
            outcome_confounded: 0.91,
            ux_visible: 0.4,
            ux_confidence: 0.62,
            who_agrees: 0.05,
            measurement_loud: false,
        };
        let decision = features.decision();
        assert!(!decision.admit_gold);
        assert_eq!(features.regime, "occupancy-model");
    }

    #[test]
    fn visible_unconfounded_who_keeps_gold_and_scales() {
        let features = GoldDistillFeatures {
            regime: "occupancy-browser".to_string(),
            regime_confidence: 0.80,
            target_visible: 0.92,
            outcome_confounded: 0.10,
            ux_visible: 2.0,
            ux_confidence: 0.78,
            who_agrees: 0.94,
            measurement_loud: false,
        };
        let decision = features.decision();
        assert!(decision.admit_gold);
        assert!(
            decision.quality_scale > 0.70,
            "scale={}",
            decision.quality_scale
        );
    }

    #[test]
    fn unused_judgments_fail_closed_without_blocking() {
        let features = GoldDistillFeatures::unused();
        let decision = features.decision();
        assert!(decision.admit_gold);
        assert!((decision.quality_scale - 1.0).abs() < f64::EPSILON);
        assert!(features.is_unused());
    }

    #[test]
    fn idle_qos_is_a_code_rule_not_a_model_weight() {
        assert!(idle_qos_should_block_gold(
            "interaction_qos:task_qos",
            REGIME_IDLE
        ));
        assert!(!idle_qos_should_block_gold("boost:Editor", REGIME_IDLE));
    }

    #[test]
    fn local_features_stay_unused_without_loud_evidence() {
        let features = local_features(&DistillEpisodeState {
            action_key: "boost:Editor".to_string(),
            memory_pressure: 0.50,
            ram_occupancy: 0.70,
            ..DistillEpisodeState::default()
        });
        let decision = features.decision();
        assert!(decision.admit_gold);
        assert!((decision.quality_scale - 1.0).abs() < f64::EPSILON);
        assert!(features.regime.is_empty());
        assert!(features.is_unused());
    }

    #[test]
    fn measured_effect_is_a_used_label_without_inventing_agreement() {
        let harmful = local_features(&DistillEpisodeState {
            action_key: "boost:Editor".to_string(),
            target: "Editor".to_string(),
            memory_pressure: 0.19,
            ram_occupancy: 0.36,
            swap_bytes: 0,
            measured_utility: Some(-0.25),
            ..DistillEpisodeState::default()
        });
        assert!(harmful.measurement_loud);
        assert!(!harmful.is_unused());
        assert!(harmful.decision().admit_gold);
        assert!((harmful.decision().quality_scale - 1.0).abs() < f64::EPSILON);
        assert!((harmful.who_agrees - 0.50).abs() < f64::EPSILON);
        assert!((harmful.target_visible - 0.50).abs() < f64::EPSILON);

        let tie = local_features(&DistillEpisodeState {
            action_key: "boost:Editor".to_string(),
            measured_utility: Some(0.0),
            ..DistillEpisodeState::default()
        });
        assert!(!tie.measurement_loud);
        assert!(tie.is_unused());

        let confounded = local_features(&DistillEpisodeState {
            action_key: "boost:Editor".to_string(),
            measured_utility: Some(-0.25),
            confounder_count: 3,
            target_present_after: Some(false),
            ..DistillEpisodeState::default()
        });
        assert!(confounded.measurement_loud);
        assert!(!confounded.decision().admit_gold);
    }

    #[test]
    fn local_features_block_idle_qos_and_loud_confound() {
        let idle = local_features(&DistillEpisodeState {
            action_key: "interaction_qos:task_qos".to_string(),
            memory_pressure: 0.20,
            ram_occupancy: 0.30,
            ..DistillEpisodeState::default()
        });
        assert_eq!(idle.regime, REGIME_IDLE);
        assert!(idle_qos_should_block_gold(
            "interaction_qos:task_qos",
            &idle.regime
        ));

        let confounded = local_features(&DistillEpisodeState {
            action_key: "boost:Editor".to_string(),
            confounder_count: 3,
            target_present_after: Some(false),
            ..DistillEpisodeState::default()
        });
        assert!(!confounded.decision().admit_gold);
    }

    #[test]
    fn distill_prior_abstains_only_after_repeated_confound() {
        let mut prior = DistillPrior::default();
        let confounded = GoldDistillFeatures {
            outcome_confounded: 0.91,
            target_visible: 0.10,
            who_agrees: 0.10,
            measurement_loud: false,
            ux_visible: 0.4,
            ux_confidence: 0.70,
            ..GoldDistillFeatures::unused()
        };
        assert!((prior.tick_scale("boost:Editor") - 1.0).abs() < f64::EPSILON);
        prior.observe("boost:Editor", &confounded);
        prior.observe("boost:Editor", &confounded);
        assert!((prior.tick_scale("boost:Editor") - 1.0).abs() < f64::EPSILON);
        prior.observe("boost:Editor", &confounded);
        assert!(prior.tick_scale("boost:Editor") < TICK_ABSTAIN);
        assert!((prior.tick_scale("freeze:Other") - 1.0).abs() < f64::EPSILON);
    }
}

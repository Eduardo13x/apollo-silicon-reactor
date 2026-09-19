//! Offline TypeSafe distill of closed actuator Gold.
//!
//! Productive System One (Choice / Noul / Score) labels a resolved episode so
//! code can reweight learners. This module never calls the network, never
//! actuates, and never moves AIS. Missing or unused judgments fail closed:
//! leave Gold and quality unchanged.

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

/// Ignore a Choice/Score whose mass is too flat to use.
pub const CONFIDENCE_USE: f64 = 0.35;
/// Noul near 0.5 is a tie, not a medium-strength yes.
pub const NOUL_TIE: f64 = 0.15;
/// High confound: do not admit the episode as Gold.
pub const CONFOUND_BLOCK: f64 = 0.65;

const MODEL: &str = "jev-latest";

const REGIME_IDLE: &str = "idle";
const REGIME_BROWSER: &str = "occupancy-browser";
const REGIME_MODEL: &str = "occupancy-model";
const REGIME_JETSAM: &str = "jetsam";
const REGIME_MEDIA: &str = "media";
const REGIME_BUILD: &str = "build";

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
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DistillDecision {
    pub admit_gold: bool,
    pub quality_scale: f64,
}

impl GoldDistillFeatures {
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
}

fn used_noul(value: f64) -> bool {
    value.is_finite() && (value - 0.5).abs() >= NOUL_TIE
}

/// Request body for the offline TypeSafe System One call. Callers that hold a
/// key send this; the daemon tick never does.
pub fn typesafe_request(state: &DistillEpisodeState) -> Value {
    json!({
        "state": state,
        "model": MODEL,
        "questions": typesafe_questions(),
    })
}

pub fn typesafe_questions() -> Value {
    json!({
        "regime": {
            "type": "choice",
            "instructions": "Which memory/workload regime best describes this closed Apollo episode? Use occupancy-browser when Helium/Chromium/Cursor hold RAM, occupancy-model when a local inference process holds RAM, jetsam when swap/compressor is the story, media when audio/video blocked reclaim, build when compilers dominate, idle when nothing worth acting on happened.",
            "criteria": {
                (REGIME_IDLE): "No meaningful occupancy or pressure change; action was a no-op or leftover.",
                (REGIME_BROWSER): "Browser/Electron helpers dominate mapped RAM.",
                (REGIME_MODEL): "A local model/python/inference process dominates mapped RAM.",
                (REGIME_JETSAM): "Swap or compressor pressure is the dominant signal.",
                (REGIME_MEDIA): "Audio/video/call is active and reclaim was correctly blocked.",
                (REGIME_BUILD): "Compiler/toolchain is the dominant actor."
            }
        },
        "target_visible": {
            "type": "noul",
            "instructions": "Was the actuated target the user-visible foreground process (or a member of that app family)?",
            "criteria": {
                "true": "Target name/pid matches foreground or its helpers.",
                "false": "Target is a different process (e.g. python3 while Helium is foreground)."
            }
        },
        "outcome_confounded": {
            "type": "noul",
            "instructions": "Is the measured utility likely caused by the user or the environment rather than the Apollo action (app quit, model unloaded, tab closed, reboot)?",
            "criteria": {
                "true": "An external event explains the before/after delta.",
                "false": "The delta is attributable to the recorded action."
            }
        },
        "ux_visible": {
            "type": "score",
            "instructions": "How visible was the effect to interactive UX (stutter, latency, foreground jank)?",
            "criteria": ["none", "faint", "clear"]
        },
        "who_agrees": {
            "type": "noul",
            "instructions": "Does matcher_who name the same process family as target? noop or empty who is disagreement.",
            "criteria": {
                "true": "who and target refer to the same app/process family.",
                "false": "who and target disagree or who is empty/noop."
            }
        }
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DistillParseError {
    MissingAnswers,
    BadType,
    NonFinite,
}

pub fn parse_answers(body: &Value) -> Result<GoldDistillFeatures, DistillParseError> {
    let answers = body
        .get("answers")
        .and_then(Value::as_object)
        .ok_or(DistillParseError::MissingAnswers)?;
    Ok(GoldDistillFeatures {
        regime: choice_used(answers, "regime")?.unwrap_or_default(),
        regime_confidence: choice_confidence(answers, "regime")?,
        target_visible: noul(answers, "target_visible")?,
        outcome_confounded: noul(answers, "outcome_confounded")?,
        ux_visible: score_value(answers, "ux_visible")?,
        ux_confidence: score_confidence(answers, "ux_visible")?,
        who_agrees: noul(answers, "who_agrees")?,
    })
}

fn choice_used(
    answers: &Map<String, Value>,
    key: &str,
) -> Result<Option<String>, DistillParseError> {
    let answer = answers.get(key).ok_or(DistillParseError::MissingAnswers)?;
    if answer.get("type").and_then(Value::as_str) != Some("choice") {
        return Err(DistillParseError::BadType);
    }
    let confidence = answer
        .get("confidence")
        .and_then(Value::as_f64)
        .ok_or(DistillParseError::BadType)?;
    if !confidence.is_finite() {
        return Err(DistillParseError::NonFinite);
    }
    if confidence < CONFIDENCE_USE {
        return Ok(None);
    }
    let choice = answer
        .get("choice")
        .and_then(Value::as_str)
        .ok_or(DistillParseError::BadType)?;
    Ok(Some(choice.to_string()))
}

fn choice_confidence(answers: &Map<String, Value>, key: &str) -> Result<f64, DistillParseError> {
    let answer = answers.get(key).ok_or(DistillParseError::MissingAnswers)?;
    let confidence = answer
        .get("confidence")
        .and_then(Value::as_f64)
        .ok_or(DistillParseError::BadType)?;
    if !confidence.is_finite() {
        return Err(DistillParseError::NonFinite);
    }
    Ok(confidence.clamp(0.0, 1.0))
}

fn noul(answers: &Map<String, Value>, key: &str) -> Result<f64, DistillParseError> {
    let answer = answers.get(key).ok_or(DistillParseError::MissingAnswers)?;
    if answer.get("type").and_then(Value::as_str) != Some("noul") {
        return Err(DistillParseError::BadType);
    }
    let value = answer
        .get("noul")
        .and_then(Value::as_f64)
        .ok_or(DistillParseError::BadType)?;
    if !value.is_finite() {
        return Err(DistillParseError::NonFinite);
    }
    Ok(value.clamp(0.0, 1.0))
}

fn score_value(answers: &Map<String, Value>, key: &str) -> Result<f64, DistillParseError> {
    let answer = answers.get(key).ok_or(DistillParseError::MissingAnswers)?;
    if answer.get("type").and_then(Value::as_str) != Some("score") {
        return Err(DistillParseError::BadType);
    }
    let value = answer
        .get("score")
        .and_then(Value::as_f64)
        .ok_or(DistillParseError::BadType)?;
    if !value.is_finite() {
        return Err(DistillParseError::NonFinite);
    }
    Ok(value)
}

fn score_confidence(answers: &Map<String, Value>, key: &str) -> Result<f64, DistillParseError> {
    let answer = answers.get(key).ok_or(DistillParseError::MissingAnswers)?;
    let confidence = answer
        .get("confidence")
        .and_then(Value::as_f64)
        .ok_or(DistillParseError::BadType)?;
    if !confidence.is_finite() {
        return Err(DistillParseError::NonFinite);
    }
    Ok(confidence.clamp(0.0, 1.0))
}

pub fn idle_qos_should_block_gold(action_key: &str, regime: &str) -> bool {
    regime == REGIME_IDLE && action_key.starts_with("interaction_qos")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn production_half(src: &str) -> &str {
        src.split("#[cfg(test)]").next().unwrap_or(src)
    }

    fn helium_python_state() -> DistillEpisodeState {
        DistillEpisodeState {
            action_key: "interaction_qos:task_qos".to_string(),
            target: "python3:pid:9".to_string(),
            foreground: "Helium".to_string(),
            matcher_who: "Helium".to_string(),
            matcher_kind: "interaction-qos".to_string(),
            matcher_lane: "task-qos".to_string(),
            expected_utility: Some(0.16),
            measured_utility: Some(0.03),
            memory_pressure: 0.71,
            ram_occupancy: 0.81,
            compressor_occupancy: 0.13,
            swap_bytes: 0,
            media_active: true,
            target_present_after: Some(false),
            confounder_count: 2,
        }
    }

    #[test]
    fn production_does_not_actuate_or_name_a_demo() {
        let production = production_half(include_str!("gold_distill.rs"));
        assert!(!production.contains("MutationAuthority"));
        assert!(!production.contains("execute_actions"));
        assert!(!production.contains("RootAction"));
        assert!(!production.contains("Jevlike"));
        assert!(!production.contains("jevlike"));
        assert!(!production.contains("api.typesafe.ai"));
    }

    #[test]
    fn request_asks_five_isolated_questions() {
        let request = typesafe_request(&helium_python_state());
        let questions = request["questions"].as_object().unwrap();
        assert_eq!(questions.len(), 5);
        assert_eq!(request["model"], MODEL);
        for key in [
            "regime",
            "target_visible",
            "outcome_confounded",
            "ux_visible",
            "who_agrees",
        ] {
            assert!(questions.contains_key(key), "{key}");
        }
        assert_eq!(questions["regime"]["type"], "choice");
        assert_eq!(questions["target_visible"]["type"], "noul");
        assert_eq!(questions["ux_visible"]["type"], "score");
        for label in [
            REGIME_IDLE,
            REGIME_BROWSER,
            REGIME_MODEL,
            REGIME_JETSAM,
            REGIME_MEDIA,
            REGIME_BUILD,
        ] {
            assert!(questions["regime"]["criteria"]
                .as_object()
                .unwrap()
                .contains_key(label));
        }
    }

    #[test]
    fn confound_blocks_gold() {
        let features = parse_answers(&json!({
            "answers": {
                "regime": {
                    "type": "choice",
                    "choice": "occupancy-model",
                    "probabilities": {
                        "idle": 0.02,
                        "occupancy-browser": 0.10,
                        "occupancy-model": 0.80,
                        "jetsam": 0.04,
                        "media": 0.02,
                        "build": 0.02
                    },
                    "confidence": 0.74
                },
                "target_visible": { "type": "noul", "noul": 0.08 },
                "outcome_confounded": { "type": "noul", "noul": 0.91 },
                "ux_visible": {
                    "type": "score",
                    "score": 0.4,
                    "legend": { "0": "none", "1": "faint", "2": "clear" },
                    "probabilities": { "0": 0.7, "1": 0.2, "2": 0.1 },
                    "confidence": 0.62
                },
                "who_agrees": { "type": "noul", "noul": 0.05 }
            }
        }))
        .unwrap();
        let decision = features.decision();
        assert!(!decision.admit_gold);
        assert_eq!(features.regime, "occupancy-model");
    }

    #[test]
    fn visible_unconfounded_who_keeps_gold_and_scales() {
        let features = parse_answers(&json!({
            "answers": {
                "regime": {
                    "type": "choice",
                    "choice": "occupancy-browser",
                    "probabilities": {
                        "idle": 0.02,
                        "occupancy-browser": 0.86,
                        "occupancy-model": 0.04,
                        "jetsam": 0.04,
                        "media": 0.02,
                        "build": 0.02
                    },
                    "confidence": 0.80
                },
                "target_visible": { "type": "noul", "noul": 0.92 },
                "outcome_confounded": { "type": "noul", "noul": 0.10 },
                "ux_visible": {
                    "type": "score",
                    "score": 2.0,
                    "legend": { "0": "none", "1": "faint", "2": "clear" },
                    "probabilities": { "0": 0.05, "1": 0.10, "2": 0.85 },
                    "confidence": 0.78
                },
                "who_agrees": { "type": "noul", "noul": 0.94 }
            }
        }))
        .unwrap();
        let decision = features.decision();
        assert!(decision.admit_gold);
        assert!(
            decision.quality_scale > 0.70,
            "scale={}",
            decision.quality_scale
        );
        assert_eq!(features.regime, "occupancy-browser");
    }

    #[test]
    fn unused_judgments_fail_closed_without_blocking() {
        let features = parse_answers(&json!({
            "answers": {
                "regime": {
                    "type": "choice",
                    "choice": "idle",
                    "probabilities": {
                        "idle": 0.22,
                        "occupancy-browser": 0.20,
                        "occupancy-model": 0.18,
                        "jetsam": 0.14,
                        "media": 0.13,
                        "build": 0.13
                    },
                    "confidence": 0.12
                },
                "target_visible": { "type": "noul", "noul": 0.50 },
                "outcome_confounded": { "type": "noul", "noul": 0.48 },
                "ux_visible": {
                    "type": "score",
                    "score": 1.0,
                    "legend": { "0": "none", "1": "faint", "2": "clear" },
                    "probabilities": { "0": 0.33, "1": 0.34, "2": 0.33 },
                    "confidence": 0.10
                },
                "who_agrees": { "type": "noul", "noul": 0.51 }
            }
        }))
        .unwrap();
        assert!(features.regime.is_empty());
        let decision = features.decision();
        assert!(decision.admit_gold);
        assert!((decision.quality_scale - 1.0).abs() < f64::EPSILON);
    }

    #[test]
    fn idle_qos_is_a_code_rule_not_a_model_weight() {
        assert!(idle_qos_should_block_gold(
            "interaction_qos:task_qos",
            REGIME_IDLE
        ));
        assert!(!idle_qos_should_block_gold("boost:Editor", REGIME_IDLE));
    }
}

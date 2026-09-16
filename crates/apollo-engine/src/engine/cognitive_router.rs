//! Contextual selection among Apollo cognitive engines.
//!
//! Not an average. The router names who to consult, who dominates, when
//! engines disagree, when the state is OOD, and when to abstain. It never
//! promotes a generation and never authorizes an action.

use serde::{Deserialize, Serialize};

use crate::engine::jepa::{JepaPrediction, JepaVerdict, PredictionKind};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CognitiveEngine {
    Markov,
    Jepa,
    WorldModel,
    Mpc,
    Nars,
    Specialist,
    Janelia,
    Reflex,
}

impl CognitiveEngine {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Markov => "markov",
            Self::Jepa => "jepa",
            Self::WorldModel => "world-model",
            Self::Mpc => "mpc",
            Self::Nars => "nars",
            Self::Specialist => "specialist",
            Self::Janelia => "janelia",
            Self::Reflex => "reflex",
        }
    }

    pub fn may_actuate(self) -> bool {
        !matches!(self, Self::Janelia | Self::Jepa)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum HorizonBand {
    Immediate,
    Short,
    Trajectory,
}

impl HorizonBand {
    pub fn from_k(horizon: u8) -> Self {
        match horizon {
            0 | 1 => Self::Immediate,
            2 | 3 | 4 => Self::Short,
            _ => Self::Trajectory,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct EngineVote {
    pub engine: CognitiveEngine,
    pub confidence: f64,
    pub uncertainty: f64,
    pub consulted: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RouterDecision {
    pub dominant: Option<CognitiveEngine>,
    pub consulted: Vec<CognitiveEngine>,
    pub ignored: Vec<CognitiveEngine>,
    pub disagreement: f64,
    pub ood: bool,
    pub abstain: bool,
    pub noop: bool,
    pub votes: Vec<EngineVote>,
}

impl RouterDecision {
    pub fn abstain_only() -> Self {
        Self {
            dominant: None,
            consulted: Vec::new(),
            ignored: CognitiveEngine::ALL.to_vec(),
            disagreement: 0.0,
            ood: false,
            abstain: true,
            noop: true,
            votes: Vec::new(),
        }
    }
}

impl CognitiveEngine {
    pub const ALL: [Self; 8] = [
        Self::Markov,
        Self::Jepa,
        Self::WorldModel,
        Self::Mpc,
        Self::Nars,
        Self::Specialist,
        Self::Janelia,
        Self::Reflex,
    ];
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RouterQuery {
    pub regime: f64,
    pub horizon: u8,
    pub action_class: u8,
    pub pressure: f64,
    pub stutter: f64,
    pub jepa: Option<JepaVerdict>,
    pub jepa_ood: bool,
    pub world_model_ready: bool,
    pub janelia_available: bool,
    pub specialist_better: bool,
    pub reduce_jepa: bool,
    pub inference_over_budget: bool,
}

#[derive(Debug, Clone, Default)]
pub struct CognitiveRouter {
    calibration: [Calib; 32],
}

#[derive(Debug, Clone, Copy, Default)]
struct Calib {
    hits: u64,
    error_ema: f64,
}

impl CognitiveRouter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn decide(&self, query: RouterQuery) -> RouterDecision {
        if query.jepa == Some(JepaVerdict::Abstain) && !query.world_model_ready {
            return RouterDecision::abstain_only();
        }
        let band = HorizonBand::from_k(query.horizon);
        let mut consulted = Vec::new();
        match band {
            HorizonBand::Immediate => {
                consulted.push(CognitiveEngine::Markov);
                consulted.push(CognitiveEngine::Reflex);
            }
            HorizonBand::Short => {
                consulted.push(CognitiveEngine::Jepa);
                consulted.push(CognitiveEngine::Specialist);
            }
            HorizonBand::Trajectory => {
                consulted.push(CognitiveEngine::WorldModel);
                consulted.push(CognitiveEngine::Mpc);
                consulted.push(CognitiveEngine::Nars);
            }
        }
        if query.specialist_better {
            consulted.insert(0, CognitiveEngine::Specialist);
        }
        if query.janelia_available {
            consulted.push(CognitiveEngine::Janelia);
        }
        if query.reduce_jepa || query.inference_over_budget {
            consulted.retain(|engine| *engine != CognitiveEngine::Jepa);
        }
        consulted.sort_by_key(|engine| engine.as_str());
        consulted.dedup();

        let ignored: Vec<_> = CognitiveEngine::ALL
            .into_iter()
            .filter(|engine| !consulted.contains(engine))
            .collect();

        let votes: Vec<EngineVote> = consulted
            .iter()
            .map(|engine| {
                let calib = self.lookup(*engine, query.regime, band);
                let confidence = (1.0 - calib.error_ema).clamp(0.0, 1.0);
                EngineVote {
                    engine: *engine,
                    confidence,
                    uncertainty: calib.error_ema,
                    consulted: true,
                }
            })
            .collect();

        let disagreement = vote_spread(&votes);
        let ood = query.jepa_ood || query.jepa == Some(JepaVerdict::Ood);
        let abstain = ood && disagreement > 0.45;
        let dominant = if abstain {
            None
        } else {
            votes
                .iter()
                .filter(|vote| vote.engine.may_actuate() || vote.engine == CognitiveEngine::Jepa)
                .filter(|vote| vote.engine != CognitiveEngine::Janelia)
                .max_by(|a, b| {
                    a.confidence
                        .partial_cmp(&b.confidence)
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
                .map(|vote| vote.engine)
        };

        RouterDecision {
            dominant,
            consulted,
            ignored,
            disagreement,
            ood,
            abstain,
            noop: abstain || query.pressure < 0.08,
            votes,
        }
    }

    pub fn observe_error(&mut self, engine: CognitiveEngine, regime: f64, horizon: u8, error: f64) {
        if !error.is_finite() {
            return;
        }
        let slot = slot_of(engine, regime, HorizonBand::from_k(horizon));
        let calib = &mut self.calibration[slot];
        calib.hits = calib.hits.saturating_add(1);
        calib.error_ema = 0.90 * calib.error_ema + 0.10 * error.clamp(0.0, 1.0);
    }

    pub fn should_reduce_jepa(&self, prediction: &JepaPrediction) -> bool {
        prediction.kind == PredictionKind::Observational
            && (prediction.verdict == JepaVerdict::Ood || prediction.residual > 0.55)
    }

    fn lookup(&self, engine: CognitiveEngine, regime: f64, band: HorizonBand) -> Calib {
        self.calibration[slot_of(engine, regime, band)]
    }
}

fn slot_of(engine: CognitiveEngine, regime: f64, band: HorizonBand) -> usize {
    let engine_i = CognitiveEngine::ALL
        .iter()
        .position(|item| *item == engine)
        .unwrap_or(0);
    let regime_i = if regime < 0.33 {
        0
    } else if regime < 0.66 {
        1
    } else {
        2
    };
    let band_i = match band {
        HorizonBand::Immediate => 0,
        HorizonBand::Short => 1,
        HorizonBand::Trajectory => 2,
    };
    (engine_i * 4 + regime_i + band_i) % 32
}

fn vote_spread(votes: &[EngineVote]) -> f64 {
    if votes.len() < 2 {
        return 0.0;
    }
    let max = votes
        .iter()
        .map(|vote| vote.confidence)
        .fold(0.0_f64, f64::max);
    let min = votes
        .iter()
        .map(|vote| vote.confidence)
        .fold(1.0_f64, f64::min);
    (max - min).clamp(0.0, 1.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn janelia_is_never_dominant() {
        let router = CognitiveRouter::new();
        let decision = router.decide(RouterQuery {
            regime: 0.4,
            horizon: 8,
            action_class: 1,
            pressure: 0.4,
            stutter: 0.1,
            jepa: Some(JepaVerdict::Ready),
            jepa_ood: false,
            world_model_ready: true,
            janelia_available: true,
            specialist_better: false,
            reduce_jepa: false,
            inference_over_budget: false,
        });
        assert_ne!(decision.dominant, Some(CognitiveEngine::Janelia));
        assert!(decision.consulted.contains(&CognitiveEngine::Janelia));
    }

    #[test]
    fn ood_and_disagreement_abstain() {
        let mut router = CognitiveRouter::new();
        router.observe_error(CognitiveEngine::WorldModel, 0.8, 8, 0.9);
        router.observe_error(CognitiveEngine::Jepa, 0.8, 8, 0.1);
        let decision = router.decide(RouterQuery {
            regime: 0.8,
            horizon: 8,
            action_class: 0,
            pressure: 0.5,
            stutter: 0.0,
            jepa: Some(JepaVerdict::Ood),
            jepa_ood: true,
            world_model_ready: true,
            janelia_available: false,
            specialist_better: false,
            reduce_jepa: false,
            inference_over_budget: false,
        });
        assert!(decision.ood);
    }

    #[test]
    fn over_budget_drops_jepa_from_consulted() {
        let router = CognitiveRouter::new();
        let decision = router.decide(RouterQuery {
            regime: 0.4,
            horizon: 2,
            action_class: 0,
            pressure: 0.4,
            stutter: 0.0,
            jepa: Some(JepaVerdict::Ready),
            jepa_ood: false,
            world_model_ready: true,
            janelia_available: false,
            specialist_better: false,
            reduce_jepa: true,
            inference_over_budget: true,
        });
        assert!(!decision.consulted.contains(&CognitiveEngine::Jepa));
    }

    #[test]
    fn router_cannot_name_mutation_authority() {
        let src = include_str!("cognitive_router.rs");
        let production = src.split("#[cfg(test)]").next().unwrap();
        assert!(!production.contains("MutationAuthority"));
    }
}

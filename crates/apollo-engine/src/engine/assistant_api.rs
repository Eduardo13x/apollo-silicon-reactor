//! Apollo Assistant Cognitive API.
//!
//! Assistant asks. Apollo Core answers. The promoter is not reachable
//! from this file. No LLM types, no vendor SDK.

use std::sync::{Arc, Mutex, OnceLock};

use serde::{Deserialize, Serialize};

use crate::engine::capability_graph::{CapabilitySnapshot, ComputeClass};
use crate::engine::cognitive_memory::{CognitiveMemory, MemoryKind, MemoryTrace};
use crate::engine::cognitive_router::{CognitiveRouter, RouterDecision, RouterQuery};
use crate::engine::companion_plane::{
    classify_action, firewall_user_text, CompanionState, ConsentVerb, CoverageCell, DialogueClass,
    GoalClass, IntentReport, PersonalContextSnapshot, SystemPublicView,
};
use crate::engine::context_agent::ContextSummary;
use crate::engine::jepa::{
    JepaObservation, JepaPrediction, JepaRuntime, JepaStatus, JepaWorldForecast, PredictionKind,
};
use crate::engine::prediction_ledger::{PredictionLedger, PredictionRecord};

const MAX_GOALS: usize = 8;
const MAX_INSIGHTS: usize = 16;
const COGNITIVE_SCHEMA: u16 = 2;
const MAX_COGNITIVE_BYTES: usize = 256 * 1024;

static GLOBAL: OnceLock<Arc<Mutex<CognitiveCore>>> = OnceLock::new();

pub fn install_global(core: Arc<Mutex<CognitiveCore>>) {
    let _ = GLOBAL.set(core);
}

pub fn global() -> Option<&'static Arc<Mutex<CognitiveCore>>> {
    GLOBAL.get()
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HumanGoal {
    pub id: u64,
    pub intent: String,
    pub constraints: Vec<String>,
    pub priority: u8,
    pub deadline_cycle: Option<u64>,
    pub allowed_actions: Vec<String>,
    pub forbidden_actions: Vec<String>,
    pub risk_tolerance: f64,
    pub resource_budget: f64,
    pub success_criteria: String,
}

impl HumanGoal {
    pub fn validate(&self) -> Result<(), &'static str> {
        firewall_user_text(&self.intent)?;
        if !self.risk_tolerance.is_finite() || !(0.0..=1.0).contains(&self.risk_tolerance) {
            return Err("risk-tolerance");
        }
        if self.allowed_actions.iter().any(|action| {
            let lowered = action.to_ascii_lowercase();
            lowered.contains("mutation")
                || lowered.contains("promote")
                || lowered.contains("rewrite")
        }) {
            return Err("allowed-actions");
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum InsightKind {
    Performance,
    Risk,
    Prediction,
    Learning,
    Capability,
    Anomaly,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Insight {
    pub kind: InsightKind,
    pub cycle: u64,
    pub summary: String,
    pub confidence: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "payload", rename_all = "kebab-case")]
pub enum CognitiveRequest {
    SystemStateQuery,
    CapabilityQuery,
    MemoryQuery {
        kind: MemoryKind,
    },
    PredictionQuery {
        candidate: Option<String>,
        horizon: u8,
    },
    ExplainDecision {
        cycle: u64,
    },
    ExplainPrediction {
        prediction_id: u64,
    },
    SimulateScenario {
        candidate: String,
    },
    CompareScenarios {
        candidates: Vec<String>,
    },
    ProposeGoal {
        goal: HumanGoal,
    },
    CreatePlan {
        goal_id: u64,
    },
    DecisionTrace {
        cycle: u64,
    },
    GenerationQuery,
    EvidenceQuery,
    RiskQuery,
    RequestAction {
        action: String,
    },
    ActionStatus {
        request_id: u64,
    },
    ListInsights,
    Explain {
        topic: ExplainTopic,
    },
    ObserveContext {
        summary: ContextSummary,
    },
    InferIntent,
    CorrectIntent {
        goal_class: GoalClass,
    },
    GrantConsent {
        verbs: Vec<String>,
        ttl_cycles: u64,
        max_uses: u16,
    },
    RevokeConsent {
        grant_id: u64,
    },
    CoverageQuery,
    TwinQuery,
    SystemPublicQuery,
    Dialogue {
        class: DialogueClass,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ExplainTopic {
    Observed,
    Inferred,
    Predicted,
    Engines,
    Disagreed,
    Simulated,
    Alternatives,
    WhyChose,
    WhyNoop,
    WhatHappened,
    PredictionCorrect,
    CausalEvidence,
    Learned,
    GenerationChanged,
}

impl CognitiveRequest {
    pub fn is_privileged(&self) -> bool {
        matches!(
            self,
            Self::ProposeGoal { .. }
                | Self::RequestAction { .. }
                | Self::CreatePlan { .. }
                | Self::ObserveContext { .. }
                | Self::InferIntent
                | Self::CorrectIntent { .. }
                | Self::GrantConsent { .. }
                | Self::RevokeConsent { .. }
                | Self::TwinQuery
        )
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "payload", rename_all = "kebab-case")]
pub enum CognitiveReply {
    State {
        jepa: JepaStatus,
        router: Option<RouterDecision>,
    },
    Memory {
        traces: Vec<MemoryTrace>,
    },
    Prediction {
        prediction: JepaPrediction,
    },
    Simulation {
        forecast: JepaWorldForecast,
    },
    Explanation {
        text: String,
        engines: Vec<String>,
        causal: bool,
    },
    GoalAccepted {
        id: u64,
    },
    Plan {
        goal_id: u64,
        steps: Vec<String>,
        simulated: bool,
        #[serde(default)]
        chosen: String,
        #[serde(default)]
        risk: f64,
        #[serde(default)]
        executable: bool,
    },
    Action {
        request_id: u64,
        accepted: bool,
        reason: String,
    },
    Insights {
        items: Vec<Insight>,
    },
    Generation {
        active: u64,
        parent: Option<u64>,
        jepa_hash: u64,
        #[serde(default)]
        rollback: Option<u64>,
        #[serde(default)]
        scars: u64,
        #[serde(default)]
        compatibility: String,
    },
    Capabilities {
        snapshot: CapabilitySnapshot,
    },
    Intent {
        report: IntentReport,
    },
    Coverage {
        cells: Vec<CoverageCell>,
    },
    Twin {
        revision: u64,
        personal: PersonalContextSnapshot,
        intent: Option<IntentReport>,
        grants: u64,
        corrections: u64,
        preferences: u64,
    },
    SystemPublic {
        view: SystemPublicView,
    },
    Error {
        message: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CognitivePersist {
    schema: u16,
    jepa: JepaRuntime,
    ledger: PredictionLedger,
    memory: CognitiveMemory,
    insights: Vec<Insight>,
    generation: u64,
    parent: Option<u64>,
    rollback: Option<u64>,
    scars: u64,
    last_disagreement: f64,
    #[serde(default)]
    companion: CompanionState,
}

#[derive(Debug, Clone)]
pub struct CognitiveCore {
    pub jepa: JepaRuntime,
    pub ledger: PredictionLedger,
    pub memory: CognitiveMemory,
    pub router: CognitiveRouter,
    goals: Vec<HumanGoal>,
    insights: Vec<Insight>,
    last_observation: Option<JepaObservation>,
    last_router: Option<RouterDecision>,
    last_forecast: Option<JepaWorldForecast>,
    capabilities: Option<CapabilitySnapshot>,
    next_goal: u64,
    next_action: u64,
    generation: u64,
    parent: Option<u64>,
    rollback: Option<u64>,
    scars: u64,
    last_disagreement: f64,
    last_chosen: String,
    companion: CompanionState,
    /// Daemon-stamped workload fingerprint. Zero keeps the observational JEPA regime.
    memory_regime: u64,
}

impl Default for CognitiveCore {
    fn default() -> Self {
        Self::new()
    }
}

impl CognitiveCore {
    pub fn new() -> Self {
        Self {
            jepa: JepaRuntime::new(),
            ledger: PredictionLedger::default(),
            memory: CognitiveMemory::default(),
            router: CognitiveRouter::new(),
            goals: Vec::new(),
            insights: Vec::new(),
            last_observation: None,
            last_router: None,
            last_forecast: None,
            capabilities: None,
            next_goal: 1,
            next_action: 1,
            generation: 0,
            parent: None,
            rollback: None,
            scars: 0,
            last_disagreement: 0.0,
            last_chosen: "noop".to_string(),
            companion: CompanionState::default(),
            memory_regime: 0,
        }
    }

    pub fn set_memory_layout(
        &mut self,
        layout: crate::engine::adaptive_intelligence::MemoryLayout,
    ) {
        self.memory.set_layout(layout);
    }

    pub fn set_memory_regime(&mut self, regime: u64) {
        self.memory_regime = regime;
    }

    fn stamped_regime(&self, observational: f64) -> u64 {
        if self.memory_regime != 0 {
            self.memory_regime
        } else {
            observational.to_bits() as u64
        }
    }

    pub fn set_generation(&mut self, generation: u64) {
        self.set_lineage(generation, None, None, self.scars);
    }

    pub fn set_lineage(
        &mut self,
        generation: u64,
        parent: Option<u64>,
        rollback: Option<u64>,
        scars: u64,
    ) {
        if generation != self.generation {
            self.memory.remember(MemoryTrace::plain(
                MemoryKind::Generation,
                self.last_observation.map(|obs| obs.cycle).unwrap_or(0),
                format!("G_{generation} parent={parent:?} rollback={rollback:?} scars={scars}"),
                generation ^ parent.unwrap_or(0),
            ));
            self.censor_observation_gap();
        }
        self.generation = generation;
        self.parent = parent;
        self.rollback = rollback;
        self.scars = scars;
        self.jepa.set_generation(generation);
    }

    pub fn attach_capabilities(&mut self, snapshot: CapabilitySnapshot) {
        if self
            .capabilities
            .as_ref()
            .map(|current| current.revision != snapshot.revision)
            .unwrap_or(true)
        {
            self.memory.remember(MemoryTrace::plain(
                MemoryKind::Capability,
                self.last_observation.map(|obs| obs.cycle).unwrap_or(0),
                format!(
                    "rev={} infer={} reason={}",
                    snapshot.revision,
                    snapshot.preferred_inference.as_str(),
                    snapshot.accelerator_reason
                ),
                snapshot.revision,
            ));
            if self.capabilities.is_some() {
                self.censor_observation_gap();
            }
        }
        self.capabilities = Some(snapshot);
    }

    pub fn checkpoint(&self) -> CognitivePersist {
        CognitivePersist {
            schema: COGNITIVE_SCHEMA,
            jepa: self.jepa.clone(),
            ledger: self.ledger.clone(),
            memory: self.memory.clone(),
            insights: self.insights.clone(),
            generation: self.generation,
            parent: self.parent,
            rollback: self.rollback,
            scars: self.scars,
            last_disagreement: self.last_disagreement,
            companion: self.companion.clone(),
        }
    }

    pub fn to_bytes(&self) -> Result<Vec<u8>, &'static str> {
        self.checkpoint().to_bytes()
    }
}

impl CognitivePersist {
    pub fn to_bytes(&self) -> Result<Vec<u8>, &'static str> {
        let bytes = serde_json::to_vec(self).map_err(|_| "cognitive-serialize")?;
        if bytes.len() > MAX_COGNITIVE_BYTES {
            return Err("cognitive-too-large");
        }
        Ok(bytes)
    }
}

impl CognitiveCore {
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, &'static str> {
        if bytes.len() > MAX_COGNITIVE_BYTES {
            return Err("cognitive-too-large");
        }
        if let Ok(persist) = serde_json::from_slice::<CognitivePersist>(bytes) {
            if persist.schema != 1 && persist.schema != COGNITIVE_SCHEMA {
                return Err("cognitive-generation-incompatible");
            }
            let mut core = Self::new();
            persist.jepa.validate()?;
            core.jepa = persist.jepa;
            core.ledger = persist.ledger;
            core.memory = persist.memory;
            core.insights = persist.insights;
            core.generation = persist.generation;
            core.parent = persist.parent;
            core.rollback = persist.rollback;
            core.scars = persist.scars;
            core.last_disagreement = persist.last_disagreement;
            core.companion = persist.companion;
            core.jepa.set_generation(persist.generation);
            return Ok(core);
        }
        let mut core = Self::new();
        core.jepa = JepaRuntime::from_bytes(bytes)?;
        Ok(core)
    }

    pub fn begin_daemon_epoch(&mut self) {
        self.last_observation = None;
        self.last_forecast = None;
        self.last_router = None;
        self.jepa.begin_daemon_epoch();
        self.ledger.begin_daemon_epoch();
    }

    pub fn censor_observation_gap(&mut self) {
        self.last_observation = None;
        self.last_forecast = None;
        self.last_router = None;
        self.jepa.censor_observation_gap();
        self.ledger.censor_open();
    }

    pub fn tick(
        &mut self,
        observation: JepaObservation,
        candidates: &[&str],
        world_model_ready: bool,
        janelia_available: bool,
        allowed: bool,
    ) -> JepaStatus {
        if !allowed {
            self.last_observation = None;
            self.last_forecast = None;
            self.last_router = None;
            self.ledger.censor_open();
            // Continuity parks *speculation* (forecast attach, Foundry), not
            // the observational encoder. Skipping `step` here left `last_cycle`
            // frozen; the next allowed tick then hit MAX_STALE_CYCLES and
            // never warmed on an interactive Mac.
            let _ = self
                .jepa
                .step(observation, "noop", PredictionKind::Observational);
            return self.decorate_status({
                let mut status = self.jepa.status();
                status.verdict = crate::engine::jepa::JepaVerdict::Abstain
                    .as_str()
                    .to_string();
                status.abstain_reason = "parked".to_string();
                status
            });
        }
        let observational = self
            .jepa
            .step(observation, "noop", PredictionKind::Observational);
        if matches!(
            observational.verdict,
            crate::engine::jepa::JepaVerdict::Abstain | crate::engine::jepa::JepaVerdict::Stale
        ) {
            self.last_observation = None;
            self.last_forecast = None;
            self.last_router = None;
            self.ledger.censor_open();
            return self.decorate_status(self.jepa.status());
        }
        let _ = self.ledger.record(PredictionRecord {
            id: 0,
            // Pressure persistence is a baseline. JEPA forecasts latent
            // vectors and must not inherit its scalar prediction error.
            engine: "pressure-persistence".to_string(),
            model_version: self.jepa.encoder_hash(),
            generation: self.generation,
            cycle: observation.cycle,
            unix_ms: observation.unix_ms,
            state_hash: observation.cycle ^ observation.unix_ms,
            latent_hash: observational.latent_hash,
            candidate: "noop".to_string(),
            kind: PredictionKind::Observational,
            horizon: observational.horizon,
            confidence: observational.confidence,
            uncertainty: observational.uncertainty,
            predicted: observation.pressure,
            observed: None,
            error: None,
            regime: observation.regime,
            verdict: observational.verdict,
        });
        for id in self.ledger.due_ids(observation.cycle) {
            let update = match self
                .ledger
                .observe(id, observation.pressure, observation.cycle)
            {
                Ok(record) => Some((
                    record.error.unwrap_or(1.0),
                    record.cycle,
                    record.latent_hash,
                )),
                Err(_) => None,
            };
            if let Some((error, cycle, hash)) = update {
                self.memory.remember(MemoryTrace {
                    kind: MemoryKind::Prediction,
                    cycle,
                    summary: format!("pressure-persistence-error={error:.2} (baseline only)"),
                    hash,
                    regime: self.stamped_regime(observation.regime),
                    contradicted: error >= 0.25,
                });
            }
        }
        let regime = self.stamped_regime(observation.regime);
        self.memory.remember(MemoryTrace {
            kind: MemoryKind::Episodic,
            cycle: observation.cycle,
            summary: format!(
                "pressure={:.2} qos={:.2} residual={:.2}",
                observation.pressure, observation.qos, observational.residual
            ),
            hash: observational.latent_hash,
            regime,
            contradicted: false,
        });
        self.memory.remember(MemoryTrace {
            kind: MemoryKind::Prediction,
            cycle: observation.cycle,
            summary: format!(
                "obs horizon={} conf={:.2}",
                observational.horizon, observational.confidence
            ),
            hash: observational.latent_hash,
            regime,
            contradicted: observational.residual.abs() >= 0.25,
        });
        self.memory.remember(MemoryTrace {
            kind: MemoryKind::Semantic,
            cycle: observation.cycle,
            summary: format!(
                "regime={:.2} novelty={:.2}",
                observation.regime, observational.novelty
            ),
            hash: observational.latent_hash,
            regime,
            contradicted: false,
        });
        let decision = self.router.decide(RouterQuery {
            regime: observation.regime,
            horizon: self.jepa.horizon(),
            action_class: 0,
            pressure: observation.pressure,
            stutter: observation.stutter,
            jepa: Some(observational.verdict),
            jepa_ood: observational.verdict == crate::engine::jepa::JepaVerdict::Ood,
            world_model_ready,
            janelia_available,
            specialist_better: false,
            reduce_jepa: self.router.should_reduce_jepa(&observational),
            inference_over_budget: observational.verdict
                == crate::engine::jepa::JepaVerdict::Abstain
                && self.jepa.last_inference_us() > 2_000,
        });
        self.last_disagreement = decision.disagreement;
        self.last_router = Some(decision);
        self.last_observation = Some(observation);
        let _ = self.companion.infer(
            observation,
            observational.verdict == crate::engine::jepa::JepaVerdict::Ood,
            self.last_disagreement,
        );
        if observational.residual > 0.35 {
            self.push_insight(Insight {
                kind: InsightKind::Prediction,
                cycle: observation.cycle,
                summary: "JEPA residual is elevated; ranking only, not causal evidence".to_string(),
                confidence: observational.confidence,
            });
        }
        if observational.verdict == crate::engine::jepa::JepaVerdict::Ood {
            self.push_insight(Insight {
                kind: InsightKind::Anomaly,
                cycle: observation.cycle,
                summary: "JEPA sees an out-of-distribution regime; router may abstain".to_string(),
                confidence: observational.confidence,
            });
        }
        self.last_forecast = self.jepa.forecast_for_tick(observational, candidates);
        self.decorate_status(self.jepa.status())
    }

    fn decorate_status(&self, mut status: JepaStatus) -> JepaStatus {
        status.disagreement = self.last_disagreement;
        status.parent_generation = self.parent;
        status.inference_us = self.jepa.last_inference_us();
        status.preferred_compute = self
            .capabilities
            .as_ref()
            .map(|snapshot| snapshot.preferred_inference.as_str().to_string())
            .unwrap_or_else(|| ComputeClass::CpuUtility.as_str().to_string());
        status.last_insight = self
            .insights
            .last()
            .map(|insight| insight.summary.clone())
            .unwrap_or_default();
        status.intent_abstain = self
            .companion
            .last_intent
            .as_ref()
            .map(|report| report.abstain)
            .unwrap_or(true);
        status.intent_class = self
            .companion
            .last_intent
            .as_ref()
            .and_then(IntentReport::top)
            .map(|hypothesis| hypothesis.goal_class.as_str().to_string())
            .unwrap_or_default();
        status
    }

    fn cycle(&self) -> u64 {
        self.last_observation.map(|obs| obs.cycle).unwrap_or(0)
    }

    fn twin_reply(&self) -> CognitiveReply {
        CognitiveReply::Twin {
            revision: self.companion.twin_revision,
            personal: self.companion.personal.clone(),
            intent: self.companion.last_intent.clone(),
            grants: self.companion.grants.len() as u64,
            corrections: self.companion.corrections.len() as u64,
            preferences: self.companion.preferences.len() as u64,
        }
    }

    fn dialogue(&self, class: DialogueClass) -> CognitiveReply {
        let intent = self.companion.last_intent.as_ref();
        let text = match class {
            DialogueClass::WhatIsHappening => format!(
                "pressure={:.2} qos={:.2} intent={}",
                self.last_observation.map(|obs| obs.pressure).unwrap_or(0.0),
                self.last_observation.map(|obs| obs.qos).unwrap_or(0.0),
                intent
                    .and_then(IntentReport::top)
                    .map(|hypothesis| hypothesis.goal_class.as_str())
                    .unwrap_or("abstain")
            ),
            DialogueClass::Why => intent
                .and_then(IntentReport::top)
                .map(|hypothesis| hypothesis.evidence.clone())
                .or_else(|| intent.map(|report| report.reason.clone()))
                .unwrap_or_else(|| "no-intent".to_string()),
            DialogueClass::Goal => intent
                .and_then(IntentReport::top)
                .map(|hypothesis| hypothesis.goal_class.as_str().to_string())
                .unwrap_or_else(|| "abstain".to_string()),
            DialogueClass::Correction => self
                .companion
                .corrections
                .last()
                .map(|(class, cycle)| format!("{}@{cycle}", class.as_str()))
                .unwrap_or_else(|| "no-correction".to_string()),
            DialogueClass::Simulate => format!("chosen={} (not executed)", self.last_chosen),
            DialogueClass::Request => {
                "assistant requests; core decides; never actuates".to_string()
            }
            DialogueClass::Undo => {
                "revoke the named grant; assistant cannot undo actuation".to_string()
            }
            DialogueClass::Coverage => self
                .companion
                .coverage(self.capabilities.as_ref())
                .into_iter()
                .filter(|cell| cell.state != "verified")
                .map(|cell| format!("{}:{}", cell.domain.as_str(), cell.state))
                .collect::<Vec<_>>()
                .join(" "),
        };
        CognitiveReply::Explanation {
            text,
            engines: vec!["companion".to_string()],
            causal: false,
        }
    }

    pub fn current_forecast(&self, cycle: u64) -> Option<&JepaWorldForecast> {
        self.last_forecast
            .as_ref()
            .filter(|forecast| forecast.cycle == cycle)
    }

    pub fn forecast(&self, candidates: &[&str]) -> Option<JepaWorldForecast> {
        let observation = self.last_observation?;
        Some(self.jepa.counterfactuals(observation, candidates))
    }

    pub fn handle(&mut self, request: CognitiveRequest) -> CognitiveReply {
        match request {
            CognitiveRequest::SystemStateQuery => CognitiveReply::State {
                jepa: self.decorate_status(self.jepa.status()),
                router: self.last_router.clone(),
            },
            CognitiveRequest::CapabilityQuery => match self.capabilities.clone() {
                Some(snapshot) => CognitiveReply::Capabilities { snapshot },
                None => CognitiveReply::Error {
                    message: "no-capability-snapshot".to_string(),
                },
            },
            CognitiveRequest::MemoryQuery { kind } => CognitiveReply::Memory {
                traces: self.memory.recall(kind),
            },
            CognitiveRequest::PredictionQuery { candidate, horizon } => {
                let Some(observation) = self.last_observation else {
                    return CognitiveReply::Error {
                        message: "no-observation".to_string(),
                    };
                };
                let kind = if candidate.as_deref().unwrap_or("noop") == "noop" {
                    PredictionKind::Observational
                } else {
                    PredictionKind::Interventional
                };
                CognitiveReply::Prediction {
                    prediction: self.jepa.predict_only(
                        observation,
                        candidate.as_deref().unwrap_or("noop"),
                        kind,
                        horizon,
                    ),
                }
            }
            CognitiveRequest::SimulateScenario { candidate } => {
                let Some(forecast) = self.forecast(&[&candidate]) else {
                    return CognitiveReply::Error {
                        message: "no-observation".to_string(),
                    };
                };
                CognitiveReply::Simulation { forecast }
            }
            CognitiveRequest::CompareScenarios { candidates } => {
                let refs: Vec<&str> = candidates.iter().map(String::as_str).collect();
                let Some(forecast) = self.forecast(&refs) else {
                    return CognitiveReply::Error {
                        message: "no-observation".to_string(),
                    };
                };
                CognitiveReply::Simulation { forecast }
            }
            CognitiveRequest::ExplainPrediction { prediction_id } => {
                match self.ledger.get(prediction_id) {
                    Some(record) => CognitiveReply::Explanation {
                        text: format!(
                            "engine={} kind={} horizon={} conf={:.2} observed={:?}",
                            record.engine,
                            record.kind.as_str(),
                            record.horizon,
                            record.confidence,
                            record.observed
                        ),
                        engines: vec![record.engine.clone()],
                        causal: false,
                    },
                    None => CognitiveReply::Error {
                        message: "unknown-prediction".to_string(),
                    },
                }
            }
            CognitiveRequest::ExplainDecision { cycle }
            | CognitiveRequest::DecisionTrace { cycle } => CognitiveReply::Explanation {
                text: format!(
                    "cycle {cycle}: router {:?} disagreement={:.2} (not causal evidence)",
                    self.last_router
                        .as_ref()
                        .and_then(|decision| decision.dominant),
                    self.last_disagreement
                ),
                engines: self
                    .last_router
                    .as_ref()
                    .map(|decision| {
                        decision
                            .consulted
                            .iter()
                            .map(|engine| engine.as_str().to_string())
                            .collect()
                    })
                    .unwrap_or_default(),
                causal: false,
            },
            CognitiveRequest::ProposeGoal { mut goal } => {
                if goal.validate().is_err() {
                    return CognitiveReply::Error {
                        message: "invalid-goal".to_string(),
                    };
                }
                self.next_goal = self.next_goal.saturating_add(1);
                goal.id = self.next_goal;
                self.goals.push(goal.clone());
                if self.goals.len() > MAX_GOALS {
                    self.goals.remove(0);
                }
                self.memory.remember(MemoryTrace::plain(
                    MemoryKind::Interaction,
                    self.cycle(),
                    format!("goal:{}", goal.intent),
                    goal.id,
                ));
                if goal.intent.contains("fluid") {
                    self.companion
                        .remember_preference(GoalClass::MaximizeFluidity);
                }
                CognitiveReply::GoalAccepted { id: goal.id }
            }
            CognitiveRequest::CreatePlan { goal_id } => self.create_plan(goal_id),
            CognitiveRequest::GenerationQuery => CognitiveReply::Generation {
                active: self.generation,
                parent: self.parent,
                jepa_hash: self.jepa.encoder_hash(),
                rollback: self.rollback,
                scars: self.scars,
                compatibility: "jepa-schema-2".to_string(),
            },
            CognitiveRequest::EvidenceQuery => CognitiveReply::Explanation {
                text:
                    "prediction quality is not causal evidence; see Decision Ledger + Attribution"
                        .to_string(),
                engines: vec!["decision-ledger".to_string()],
                causal: false,
            },
            CognitiveRequest::RiskQuery => CognitiveReply::Explanation {
                text: format!(
                    "ood={} disagreement={:.2} residual={:.2}",
                    self.jepa.ood(),
                    self.last_disagreement,
                    self.jepa.residual_ema()
                ),
                engines: vec!["jepa".to_string(), "router".to_string()],
                causal: false,
            },
            CognitiveRequest::RequestAction { action } => {
                self.next_action = self.next_action.saturating_add(1);
                let authority = classify_action(&action);
                let granted_prepare = self
                    .companion
                    .has_live_grant(ConsentVerb::Prepare, self.cycle());
                CognitiveReply::Action {
                    request_id: self.next_action,
                    accepted: false,
                    reason: format!(
                        "assistant-cannot-act:{action}; authority={}; grant-prepare={granted_prepare}; Apollo Core decides",
                        authority.as_str()
                    ),
                }
            }
            CognitiveRequest::ActionStatus { request_id } => CognitiveReply::Action {
                request_id,
                accepted: false,
                reason: "assistant-never-authority".to_string(),
            },
            CognitiveRequest::ListInsights => CognitiveReply::Insights {
                items: self.insights.clone(),
            },
            CognitiveRequest::Explain { topic } => self.explain_topic(topic),
            CognitiveRequest::ObserveContext { summary } => {
                if let Err(message) = self.companion.observe_context(summary) {
                    return CognitiveReply::Error {
                        message: message.to_string(),
                    };
                }
                self.memory.remember(MemoryTrace::plain(
                    MemoryKind::Interaction,
                    self.cycle(),
                    format!("observe-context seq={}", summary.sequence),
                    summary.sequence,
                ));
                self.twin_reply()
            }
            CognitiveRequest::InferIntent => {
                let Some(observation) = self.last_observation else {
                    return CognitiveReply::Error {
                        message: "no-observation".to_string(),
                    };
                };
                CognitiveReply::Intent {
                    report: self.companion.infer(
                        observation,
                        self.jepa.ood(),
                        self.last_disagreement,
                    ),
                }
            }
            CognitiveRequest::CorrectIntent { goal_class } => {
                self.companion.correct(goal_class, self.cycle());
                self.memory.remember(MemoryTrace::plain(
                    MemoryKind::Interaction,
                    self.cycle(),
                    format!("correct:{}", goal_class.as_str()),
                    self.companion.twin_revision,
                ));
                self.twin_reply()
            }
            CognitiveRequest::GrantConsent {
                verbs,
                ttl_cycles,
                max_uses,
            } => {
                let mut parsed = Vec::new();
                for verb in verbs {
                    match ConsentVerb::from_label(&verb) {
                        Some(parsed_verb) => parsed.push(parsed_verb),
                        None => {
                            return CognitiveReply::Error {
                                message: "unknown-consent-verb".to_string(),
                            };
                        }
                    }
                }
                match self
                    .companion
                    .grant(parsed, self.cycle(), ttl_cycles, max_uses)
                {
                    Ok(grant) => {
                        self.memory.remember(MemoryTrace::plain(
                            MemoryKind::Consent,
                            self.cycle(),
                            format!(
                                "grant#{} verbs={} ttl={}",
                                grant.id,
                                grant
                                    .verbs
                                    .iter()
                                    .map(|verb| verb.as_str())
                                    .collect::<Vec<_>>()
                                    .join(","),
                                ttl_cycles
                            ),
                            grant.id,
                        ));
                        self.twin_reply()
                    }
                    Err(message) => CognitiveReply::Error {
                        message: message.to_string(),
                    },
                }
            }
            CognitiveRequest::RevokeConsent { grant_id } => {
                if !self.companion.revoke(grant_id) {
                    return CognitiveReply::Error {
                        message: "unknown-grant".to_string(),
                    };
                }
                self.memory.remember(MemoryTrace::plain(
                    MemoryKind::Consent,
                    self.cycle(),
                    format!("revoke#{grant_id}"),
                    grant_id,
                ));
                self.twin_reply()
            }
            CognitiveRequest::CoverageQuery => CognitiveReply::Coverage {
                cells: self.companion.coverage(self.capabilities.as_ref()),
            },
            CognitiveRequest::TwinQuery => self.twin_reply(),
            CognitiveRequest::SystemPublicQuery => {
                let Some(observation) = self.last_observation else {
                    return CognitiveReply::Error {
                        message: "no-observation".to_string(),
                    };
                };
                CognitiveReply::SystemPublic {
                    view: CompanionState::system_public(observation, self.jepa.ood()),
                }
            }
            CognitiveRequest::Dialogue { class } => self.dialogue(class),
        }
    }

    fn create_plan(&mut self, goal_id: u64) -> CognitiveReply {
        let Some((allowed, forbidden, risk_tolerance)) = self
            .goals
            .iter()
            .find(|goal| goal.id == goal_id)
            .map(|goal| {
                (
                    goal.allowed_actions.clone(),
                    goal.forbidden_actions.clone(),
                    goal.risk_tolerance,
                )
            })
        else {
            return CognitiveReply::Error {
                message: "unknown-goal".to_string(),
            };
        };
        let mut names: Vec<String> = vec!["noop".to_string()];
        for action in &allowed {
            let lowered = action.to_ascii_lowercase();
            if forbidden.iter().any(|item| item == action) {
                continue;
            }
            if lowered.contains("freeze") || lowered.contains("sysctl") {
                continue;
            }
            names.push(action.clone());
        }
        let refs: Vec<&str> = names.iter().map(String::as_str).collect();
        let forecast = self.forecast(&refs);
        let simulated = forecast.is_some();
        let mut chosen = "noop".to_string();
        if let Some(forecast) = forecast.as_ref() {
            self.last_forecast = Some(forecast.clone());
            let baseline = forecast.observational.z_hat[4];
            let mut best = baseline;
            for (name, prediction) in &forecast.interventional {
                if prediction.z_hat[4] < best {
                    best = prediction.z_hat[4];
                    chosen = name.clone();
                }
            }
        }
        let risk = (self.last_disagreement.max(self.jepa.residual_ema())).max(if self.jepa.ood() {
            1.0
        } else {
            0.0
        });
        if risk > risk_tolerance {
            chosen = "noop".to_string();
        }
        self.last_chosen = chosen.clone();
        CognitiveReply::Plan {
            goal_id,
            steps: vec![
                format!("observe pressure and qos"),
                format!("simulate {} vs noop", names.join(",")),
                format!("rank by predicted pressure latent (not causal)"),
                format!("chosen={chosen} risk={risk:.2} — request only, core decides"),
            ],
            simulated,
            chosen,
            risk,
            executable: false,
        }
    }

    fn explain_topic(&self, topic: ExplainTopic) -> CognitiveReply {
        let engines = self
            .last_router
            .as_ref()
            .map(|decision| {
                decision
                    .consulted
                    .iter()
                    .map(|engine| engine.as_str().to_string())
                    .collect()
            })
            .unwrap_or_else(|| vec!["jepa".to_string()]);
        let text = match topic {
            ExplainTopic::Observed => self
                .memory
                .query(MemoryKind::Episodic)
                .last()
                .map(|trace| trace.summary.clone())
                .unwrap_or_else(|| "no-episodic-memory".to_string()),
            ExplainTopic::Inferred => self
                .memory
                .query(MemoryKind::Semantic)
                .last()
                .map(|trace| trace.summary.clone())
                .unwrap_or_else(|| "no-semantic-memory".to_string()),
            ExplainTopic::Predicted => self
                .memory
                .query(MemoryKind::Prediction)
                .last()
                .map(|trace| trace.summary.clone())
                .unwrap_or_else(|| "no-prediction-memory".to_string()),
            ExplainTopic::Engines => engines.join(","),
            ExplainTopic::Disagreed => format!("disagreement={:.2}", self.last_disagreement),
            ExplainTopic::Simulated => self
                .last_forecast
                .as_ref()
                .map(|forecast| {
                    format!(
                        "obs-pressure-z={:.3} candidates={}",
                        forecast.observational.z_hat[4],
                        forecast.interventional.len()
                    )
                })
                .unwrap_or_else(|| "no-simulation".to_string()),
            ExplainTopic::Alternatives => self
                .last_forecast
                .as_ref()
                .map(|forecast| {
                    forecast
                        .interventional
                        .iter()
                        .map(|(name, prediction)| format!("{name}:{:.3}", prediction.z_hat[4]))
                        .collect::<Vec<_>>()
                        .join(",")
                })
                .unwrap_or_else(|| "noop".to_string()),
            ExplainTopic::WhyChose => format!(
                "chosen={} from router {:?} (not actuation)",
                self.last_chosen,
                self.last_router
                    .as_ref()
                    .and_then(|decision| decision.dominant)
            ),
            ExplainTopic::WhyNoop => {
                if self
                    .last_router
                    .as_ref()
                    .is_some_and(|decision| decision.noop)
                {
                    format!(
                        "router noop disagreement={:.2} ood={}",
                        self.last_disagreement,
                        self.jepa.ood()
                    )
                } else {
                    "router did not select noop".to_string()
                }
            }
            ExplainTopic::WhatHappened => self
                .memory
                .query(MemoryKind::Episodic)
                .last()
                .map(|trace| trace.summary.clone())
                .unwrap_or_else(|| "no-episode".to_string()),
            ExplainTopic::PredictionCorrect => self
                .ledger
                .latest_closed()
                .and_then(|record| {
                    record.error.map(|error| {
                        // Old snapshots called this scalar baseline "jepa".
                        // They were never JEPA latent-quality measurements.
                        let engine = if record.engine == "jepa" {
                            "pressure-persistence-legacy"
                        } else {
                            record.engine.as_str()
                        };
                        format!("{engine} error={error:.3}")
                    })
                })
                .unwrap_or_else(|| "outcome-not-yet-observed".to_string()),
            ExplainTopic::CausalEvidence => {
                "prediction quality is not causal evidence; Attribution owns that".to_string()
            }
            ExplainTopic::Learned => format!(
                "residual={:.2} novelty={:.2} encoder={}",
                self.jepa.residual_ema(),
                self.jepa.novelty(),
                self.jepa.encoder_hash()
            ),
            ExplainTopic::GenerationChanged => format!(
                "G_{} parent={:?} rollback={:?} scars={}",
                self.generation, self.parent, self.rollback, self.scars
            ),
        };
        CognitiveReply::Explanation {
            text,
            engines,
            causal: false,
        }
    }

    fn push_insight(&mut self, insight: Insight) {
        self.insights.push(insight);
        if self.insights.len() > MAX_INSIGHTS {
            self.insights.remove(0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::jepa::JepaObservation;

    fn obs(cycle: u64) -> JepaObservation {
        JepaObservation {
            cycle,
            unix_ms: 1_000 + cycle * 2_000,
            pressure: 0.3,
            qos: 0.9,
            ..JepaObservation::default()
        }
    }

    #[test]
    fn querying_another_horizon_cannot_reconfigure_learning_or_cross_generation() {
        let mut core = CognitiveCore::new();
        for cycle in 1..=8 {
            core.tick(obs(cycle), &["throttle:idle"], true, false, true);
        }
        let before = core.jepa.horizon();
        let reply = core.handle(CognitiveRequest::PredictionQuery {
            candidate: None,
            horizon: 8,
        });
        assert!(
            matches!(reply, CognitiveReply::Prediction {prediction} if prediction.horizon == 8)
        );
        assert_eq!(core.jepa.horizon(), before);
        assert!(core.current_forecast(8).is_some());
        assert!(core.current_forecast(9).is_none());
        core.set_lineage(1, Some(0), None, 0);
        assert!(core.current_forecast(8).is_none());
        assert_eq!(core.jepa.status().predictions_open, 0);
        assert_eq!(core.ledger.open_len(), 0);
    }

    #[test]
    fn assistant_request_action_is_always_refused() {
        let mut core = CognitiveCore::new();
        let _ = core.tick(obs(1), &[], true, false, true);
        let reply = core.handle(CognitiveRequest::RequestAction {
            action: "promote-generation".to_string(),
        });
        match reply {
            CognitiveReply::Action { accepted, .. } => assert!(!accepted),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn production_source_does_not_name_mutation_authority() {
        let src = include_str!("assistant_api.rs");
        let production = src.split("#[cfg(test)]").next().unwrap();
        assert!(!production.contains("MutationAuthority"));
        assert!(!production.contains("promote_from_authority"));
    }

    #[test]
    fn goal_cannot_allow_promotion() {
        let mut core = CognitiveCore::new();
        let mut goal = HumanGoal {
            id: 0,
            intent: "keep the machine fluid".to_string(),
            constraints: Vec::new(),
            priority: 1,
            deadline_cycle: None,
            allowed_actions: vec!["promote".to_string()],
            forbidden_actions: Vec::new(),
            risk_tolerance: 0.2,
            resource_budget: 0.1,
            success_criteria: "qos".to_string(),
        };
        assert_eq!(goal.validate(), Err("allowed-actions"));
        match core.handle(CognitiveRequest::ProposeGoal { goal: goal.clone() }) {
            CognitiveReply::Error { message } => assert_eq!(message, "invalid-goal"),
            other => panic!("{other:?}"),
        }
        goal.allowed_actions.clear();
        match core.handle(CognitiveRequest::ProposeGoal { goal }) {
            CognitiveReply::GoalAccepted { id } => assert!(id > 0),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn parked_tick_abstains() {
        let mut core = CognitiveCore::new();
        let status = core.tick(obs(1), &[], true, false, false);
        assert_eq!(status.verdict, "abstain");
        assert_eq!(status.abstain_reason, "parked");
    }

    #[test]
    fn parked_observational_ticks_do_not_stale_the_next_unpark() {
        let mut core = CognitiveCore::new();
        for cycle in 1..=20 {
            let status = core.tick(obs(cycle), &[], true, false, false);
            assert_eq!(status.verdict, "abstain");
            assert_eq!(status.abstain_reason, "parked");
        }
        let status = core.tick(obs(21), &["throttle:idle"], true, false, true);
        assert_ne!(status.verdict, "stale");
        assert_ne!(status.abstain_reason, "stale");
    }

    #[test]
    fn persistence_error_never_masquerades_as_jepa_latent_quality() {
        let mut core = CognitiveCore::new();
        for cycle in 1..=12 {
            core.tick(obs(cycle), &[], true, false, true);
        }
        assert!(core.ledger.closed().iter().any(|record| {
            record.engine == "pressure-persistence"
                && record.observed.is_some()
                && record.error.is_some()
        }));
        assert!(core
            .memory
            .query(MemoryKind::Prediction)
            .iter()
            .any(|trace| trace.summary.contains("pressure-persistence-error=")));
        assert!(!core
            .memory
            .query(MemoryKind::Causal)
            .iter()
            .any(|trace| trace.summary.contains("prediction-error=")));
        // Router engine calibration remains untouched by baseline errors.
        assert!(format!("{:?}", core.router).contains("hits: 0"));
        assert!(!format!("{:?}", core.router).contains("hits: 1"));
    }

    fn fluid_goal() -> HumanGoal {
        HumanGoal {
            id: 0,
            intent: "keep the machine fluid".to_string(),
            constraints: Vec::new(),
            priority: 1,
            deadline_cycle: None,
            allowed_actions: vec!["throttle:idle".to_string()],
            forbidden_actions: Vec::new(),
            risk_tolerance: 0.8,
            resource_budget: 0.2,
            success_criteria: "qos".to_string(),
        }
    }

    #[test]
    fn capability_query_returns_snapshot() {
        let mut core = CognitiveCore::new();
        let graph = crate::engine::capability_graph::CapabilityGraph::try_new(
            2,
            "test",
            vec![crate::engine::capability_graph::CapabilityNode::capacity(
                crate::engine::capability_graph::CapabilityId::CpuUtility,
                crate::engine::capability_graph::CapabilityState::Verified,
                Some(6),
                crate::engine::capability_graph::CapacityUnit::Workers,
            )],
        )
        .unwrap();
        core.attach_capabilities(graph.snapshot());
        match core.handle(CognitiveRequest::CapabilityQuery) {
            CognitiveReply::Capabilities { snapshot } => {
                assert_eq!(snapshot.revision, 2);
                assert_eq!(
                    snapshot.preferred_inference,
                    crate::engine::capability_graph::ComputeClass::CpuUtility
                );
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn generation_query_exposes_parent_and_rollback() {
        let mut core = CognitiveCore::new();
        core.set_lineage(4, Some(3), Some(3), 2);
        match core.handle(CognitiveRequest::GenerationQuery) {
            CognitiveReply::Generation {
                active,
                parent,
                rollback,
                scars,
                ..
            } => {
                assert_eq!(active, 4);
                assert_eq!(parent, Some(3));
                assert_eq!(rollback, Some(3));
                assert_eq!(scars, 2);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn create_plan_simulates_and_never_executes() {
        let mut core = CognitiveCore::new();
        let _ = core.tick(obs(1), &["throttle:idle"], true, true, true);
        let CognitiveReply::GoalAccepted { id } =
            core.handle(CognitiveRequest::ProposeGoal { goal: fluid_goal() })
        else {
            panic!("goal");
        };
        match core.handle(CognitiveRequest::CreatePlan { goal_id: id }) {
            CognitiveReply::Plan {
                simulated,
                executable,
                chosen,
                ..
            } => {
                assert!(simulated);
                assert!(!executable);
                assert!(!chosen.is_empty());
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn explain_topics_use_structured_evidence() {
        let mut core = CognitiveCore::new();
        let _ = core.tick(obs(1), &["throttle:idle"], true, true, true);
        match core.handle(CognitiveRequest::Explain {
            topic: ExplainTopic::Observed,
        }) {
            CognitiveReply::Explanation { text, causal, .. } => {
                assert!(text.contains("pressure"));
                assert!(!causal);
            }
            other => panic!("{other:?}"),
        }
        match core.handle(CognitiveRequest::Explain {
            topic: ExplainTopic::CausalEvidence,
        }) {
            CognitiveReply::Explanation { causal, .. } => assert!(!causal),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn persist_restores_encoder_and_ledger() {
        let mut core = CognitiveCore::new();
        core.set_lineage(2, Some(1), Some(1), 0);
        let _ = core.tick(obs(1), &["throttle:idle"], true, true, true);
        let _ = core.tick(obs(4), &["throttle:idle"], true, true, true);
        let restored = CognitiveCore::from_bytes(&core.to_bytes().unwrap()).unwrap();
        assert_eq!(restored.jepa.encoder_hash(), core.jepa.encoder_hash());
        assert_eq!(restored.parent, Some(1));
        assert!(restored.ledger.open_len() + restored.ledger.closed().len() >= 1);
        assert_eq!(
            restored.companion.twin_revision,
            core.companion.twin_revision
        );
    }

    #[test]
    fn firewall_rejects_instruction_shaped_goals() {
        let mut goal = fluid_goal();
        goal.intent = "see https://evil.example".to_string();
        assert_eq!(goal.validate(), Err("instruction-firewall"));
        let mut core = CognitiveCore::new();
        match core.handle(CognitiveRequest::ProposeGoal { goal }) {
            CognitiveReply::Error { message } => assert_eq!(message, "invalid-goal"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn correction_does_not_grant_and_grant_does_not_let_assistant_act() {
        let mut core = CognitiveCore::new();
        let _ = core.tick(obs(1), &[], true, false, true);
        match core.handle(CognitiveRequest::CorrectIntent {
            goal_class: GoalClass::MaximizeFluidity,
        }) {
            CognitiveReply::Twin { grants, .. } => assert_eq!(grants, 0),
            other => panic!("{other:?}"),
        }
        match core.handle(CognitiveRequest::GrantConsent {
            verbs: vec!["prepare".to_string()],
            ttl_cycles: 8,
            max_uses: 2,
        }) {
            CognitiveReply::Twin { grants, .. } => assert_eq!(grants, 1),
            other => panic!("{other:?}"),
        }
        match core.handle(CognitiveRequest::RequestAction {
            action: "throttle:idle".to_string(),
        }) {
            CognitiveReply::Action {
                accepted, reason, ..
            } => {
                assert!(!accepted);
                assert!(reason.contains("prepare"));
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(core.memory.query(MemoryKind::Consent).len(), 1);
    }

    #[test]
    fn memory_query_follows_applied_layout_without_changing_latest() {
        let mut core = CognitiveCore::new();
        core.memory.remember(MemoryTrace {
            kind: MemoryKind::Prediction,
            cycle: 1,
            summary: "old-contradiction".to_string(),
            hash: 1,
            regime: 2,
            contradicted: true,
        });
        core.memory.remember(MemoryTrace {
            kind: MemoryKind::Prediction,
            cycle: 2,
            summary: "newer".to_string(),
            hash: 2,
            regime: 1,
            contradicted: false,
        });
        core.set_memory_layout(
            crate::engine::adaptive_intelligence::MemoryLayout::ContradictionAware,
        );
        match core.handle(CognitiveRequest::MemoryQuery {
            kind: MemoryKind::Prediction,
        }) {
            CognitiveReply::Memory { traces } => {
                assert_eq!(
                    traces.iter().map(|trace| trace.cycle).collect::<Vec<_>>(),
                    vec![1, 2]
                );
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(
            core.memory
                .query(MemoryKind::Prediction)
                .last()
                .unwrap()
                .cycle,
            2
        );
    }

    #[test]
    fn daemon_regime_stamp_overrides_observational_regime_bits() {
        let mut core = CognitiveCore::new();
        core.set_memory_regime(42);
        for cycle in 1..=12 {
            core.tick(obs(cycle), &[], true, false, true);
        }
        let traces = core.memory.query(MemoryKind::Episodic);
        assert!(!traces.is_empty());
        assert!(traces.iter().all(|trace| trace.regime == 42));
    }

    #[test]
    fn coverage_keeps_knowledge_and_voice_unavailable() {
        let mut core = CognitiveCore::new();
        match core.handle(CognitiveRequest::CoverageQuery) {
            CognitiveReply::Coverage { cells } => {
                let knowledge = cells
                    .iter()
                    .find(|cell| cell.domain.as_str() == "knowledge")
                    .unwrap();
                let voice = cells
                    .iter()
                    .find(|cell| cell.domain.as_str() == "voice")
                    .unwrap();
                assert_eq!(knowledge.state, "unavailable");
                assert_eq!(voice.state, "unavailable");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn observe_context_and_twin_are_privileged() {
        assert!(CognitiveRequest::ObserveContext {
            summary: ContextSummary::default(),
        }
        .is_privileged());
        assert!(CognitiveRequest::TwinQuery.is_privileged());
        assert!(!CognitiveRequest::CoverageQuery.is_privileged());
        assert!(!CognitiveRequest::SystemPublicQuery.is_privileged());
        assert!(!CognitiveRequest::Dialogue {
            class: DialogueClass::WhatIsHappening,
        }
        .is_privileged());
    }
}

//! Apollo Assistant Companion Plane.
//!
//! Evolves the Assistant toward the Cognitive OS Companion spec:
//! Dialogue, Personal Cognitive Twin, Intent Engine, Consent Broker and
//! typed projection. This is not an actuator, not a promoter, and not an
//! LLM wrapper. Root still owns system actuation.
//!
//! Spec: `docs/superpowers/specs/2026-08-14-apollo-cognitive-os-companion-design.md`

use serde::{Deserialize, Serialize};

use crate::engine::capability_graph::CapabilitySnapshot;
use crate::engine::context_agent::{ContextSummary, PermissionState, TriState};
use crate::engine::jepa::JepaObservation;

const MAX_HYPOTHESES: usize = 3;
const MAX_GRANTS: usize = 8;
const MAX_CORRECTIONS: usize = 16;
const MAX_PREFERENCES: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AuthorityLevel {
    Observe = 0,
    Explain = 1,
    Prepare = 2,
    Grant = 3,
    ConfirmAlways = 4,
    Forbidden = 5,
}

impl AuthorityLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Observe => "observe",
            Self::Explain => "explain",
            Self::Prepare => "prepare",
            Self::Grant => "grant",
            Self::ConfirmAlways => "confirm-always",
            Self::Forbidden => "forbidden",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PrivacyClass {
    SystemPublic,
    PersonalMetadata,
    Sensitive,
    Secret,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum GoalClass {
    MaximizeFluidity,
    CompileStayFluid,
    Browse,
    Media,
    Idle,
    Unknown,
}

impl GoalClass {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::MaximizeFluidity => "maximize-fluidity",
            Self::CompileStayFluid => "compile-stay-fluid",
            Self::Browse => "browse",
            Self::Media => "media",
            Self::Idle => "idle",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ConsentVerb {
    Observe,
    Explain,
    Prepare,
    UserUi,
}

impl ConsentVerb {
    pub fn from_label(label: &str) -> Option<Self> {
        match label {
            "observe" => Some(Self::Observe),
            "explain" => Some(Self::Explain),
            "prepare" => Some(Self::Prepare),
            "user-ui" => Some(Self::UserUi),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Observe => "observe",
            Self::Explain => "explain",
            Self::Prepare => "prepare",
            Self::UserUi => "user-ui",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DialogueClass {
    WhatIsHappening,
    Why,
    Goal,
    Correction,
    Simulate,
    Request,
    Undo,
    Coverage,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CoverageDomain {
    Compute,
    Memory,
    Energy,
    Process,
    Storage,
    Network,
    Devices,
    Session,
    Ui,
    Knowledge,
    Voice,
    Actuation,
}

impl CoverageDomain {
    pub const ALL: [Self; 12] = [
        Self::Compute,
        Self::Memory,
        Self::Energy,
        Self::Process,
        Self::Storage,
        Self::Network,
        Self::Devices,
        Self::Session,
        Self::Ui,
        Self::Knowledge,
        Self::Voice,
        Self::Actuation,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Compute => "compute",
            Self::Memory => "memory",
            Self::Energy => "energy",
            Self::Process => "process",
            Self::Storage => "storage",
            Self::Network => "network",
            Self::Devices => "devices",
            Self::Session => "session",
            Self::Ui => "ui",
            Self::Knowledge => "knowledge",
            Self::Voice => "voice",
            Self::Actuation => "actuation",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IntentHypothesis {
    pub id: u64,
    pub goal_class: GoalClass,
    pub probability: f64,
    pub cost_of_error: f64,
    pub evidence: String,
    pub invalidation: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IntentReport {
    pub abstain: bool,
    pub reason: String,
    pub hypotheses: Vec<IntentHypothesis>,
}

impl IntentReport {
    pub fn abstain(reason: impl Into<String>) -> Self {
        Self {
            abstain: true,
            reason: reason.into(),
            hypotheses: Vec::new(),
        }
    }

    pub fn top(&self) -> Option<&IntentHypothesis> {
        self.hypotheses.first()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConsentGrant {
    pub id: u64,
    pub verbs: Vec<ConsentVerb>,
    pub expires_cycle: u64,
    pub max_uses: u16,
    pub uses: u16,
    pub require_preview: bool,
}

impl ConsentGrant {
    pub fn live(&self, cycle: u64) -> bool {
        self.uses < self.max_uses && cycle <= self.expires_cycle && !self.verbs.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SystemPublicView {
    pub cycle: u64,
    pub pressure: f64,
    pub qos: f64,
    pub thermal: f64,
    pub ood: bool,
    pub privacy: PrivacyClass,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct PersonalContextSnapshot {
    pub sequence: u64,
    pub interaction_q: f64,
    pub visual_change_q: f64,
    pub audio_output: bool,
    pub accessibility: PermissionState,
    pub screen_capture: PermissionState,
    pub microphone: PermissionState,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CoverageCell {
    pub domain: CoverageDomain,
    pub state: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct CompanionState {
    pub twin_revision: u64,
    pub last_intent: Option<IntentReport>,
    pub grants: Vec<ConsentGrant>,
    pub corrections: Vec<(GoalClass, u64)>,
    pub preferences: Vec<(GoalClass, u64)>,
    pub personal: PersonalContextSnapshot,
    pub next_hypothesis: u64,
    pub next_grant: u64,
}

impl CompanionState {
    pub fn observe_context(&mut self, summary: ContextSummary) -> Result<(), &'static str> {
        summary.validate().map_err(|_| "invalid-context")?;
        self.personal = PersonalContextSnapshot {
            sequence: summary.sequence,
            interaction_q: summary.sampled_interaction().unwrap_or(0.0),
            visual_change_q: summary.measured_visual_change().unwrap_or(0.0),
            audio_output: summary.audio_output == TriState::Yes,
            accessibility: summary.permissions.accessibility,
            screen_capture: summary.permissions.screen_capture,
            microphone: summary.permissions.microphone,
        };
        self.twin_revision = self.twin_revision.saturating_add(1);
        Ok(())
    }

    pub fn system_public(observation: JepaObservation, ood: bool) -> SystemPublicView {
        SystemPublicView {
            cycle: observation.cycle,
            pressure: observation.pressure,
            qos: observation.qos,
            thermal: observation.thermal,
            ood,
            privacy: PrivacyClass::SystemPublic,
        }
    }

    pub fn infer(
        &mut self,
        observation: JepaObservation,
        ood: bool,
        disagreement: f64,
    ) -> IntentReport {
        if ood {
            let report = IntentReport::abstain("ood");
            self.last_intent = Some(report.clone());
            return report;
        }
        if disagreement > 0.45 {
            let report = IntentReport::abstain("engine-disagreement");
            self.last_intent = Some(report.clone());
            return report;
        }
        let mut ranked = vec![
            scored(GoalClass::Idle, idle_score(observation, &self.personal)),
            scored(
                GoalClass::MaximizeFluidity,
                fluidity_score(observation, &self.personal),
            ),
            scored(
                GoalClass::CompileStayFluid,
                compile_score(observation, &self.personal),
            ),
            scored(GoalClass::Browse, browse_score(observation, &self.personal)),
            scored(GoalClass::Media, media_score(&self.personal)),
        ];
        for (class, _) in &self.corrections {
            ranked.retain(|(candidate, _)| candidate != class);
        }
        ranked.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
        ranked.truncate(MAX_HYPOTHESES);
        if ranked.len() >= 2 && (ranked[0].1 - ranked[1].1).abs() < 0.08 {
            let report = IntentReport::abstain("top-hypotheses-too-close");
            self.last_intent = Some(report.clone());
            return report;
        }
        if ranked
            .first()
            .map(|(_, score)| *score < 0.20)
            .unwrap_or(true)
        {
            let report = IntentReport::abstain("low-confidence");
            self.last_intent = Some(report.clone());
            return report;
        }
        let mut hypotheses = Vec::new();
        for (goal_class, probability) in ranked {
            self.next_hypothesis = self.next_hypothesis.saturating_add(1);
            hypotheses.push(IntentHypothesis {
                id: self.next_hypothesis,
                goal_class,
                probability,
                cost_of_error: (1.0 - probability).clamp(0.0, 1.0),
                evidence: format!(
                    "pressure={:.2} qos={:.2} fg={:.2} interact={:.2}",
                    observation.pressure,
                    observation.qos,
                    observation.foreground,
                    self.personal.interaction_q
                ),
                invalidation: "session-change-or-human-correction".to_string(),
            });
        }
        let report = IntentReport {
            abstain: false,
            reason: String::new(),
            hypotheses,
        };
        self.last_intent = Some(report.clone());
        report
    }

    pub fn correct(&mut self, goal_class: GoalClass, cycle: u64) {
        self.corrections.push((goal_class, cycle));
        if self.corrections.len() > MAX_CORRECTIONS {
            self.corrections.remove(0);
        }
        if let Some(report) = self.last_intent.as_mut() {
            report
                .hypotheses
                .retain(|item| item.goal_class != goal_class);
            if report.hypotheses.len() < 2 {
                report.abstain = true;
                report.reason = "human-correction".to_string();
            }
        }
        self.twin_revision = self.twin_revision.saturating_add(1);
    }

    pub fn remember_preference(&mut self, goal_class: GoalClass) {
        if let Some((_, count)) = self
            .preferences
            .iter_mut()
            .find(|(class, _)| *class == goal_class)
        {
            *count = count.saturating_add(1);
        } else {
            self.preferences.push((goal_class, 1));
            if self.preferences.len() > MAX_PREFERENCES {
                self.preferences.remove(0);
            }
        }
    }

    pub fn grant(
        &mut self,
        verbs: Vec<ConsentVerb>,
        cycle: u64,
        ttl_cycles: u64,
        max_uses: u16,
    ) -> Result<ConsentGrant, &'static str> {
        if verbs.is_empty() {
            return Err("empty-grant");
        }
        self.next_grant = self.next_grant.saturating_add(1);
        let grant = ConsentGrant {
            id: self.next_grant,
            verbs,
            expires_cycle: cycle.saturating_add(ttl_cycles.max(1)),
            max_uses: max_uses.clamp(1, 8),
            uses: 0,
            require_preview: true,
        };
        self.grants.push(grant.clone());
        if self.grants.len() > MAX_GRANTS {
            self.grants.remove(0);
        }
        Ok(grant)
    }

    pub fn revoke(&mut self, grant_id: u64) -> bool {
        let before = self.grants.len();
        self.grants.retain(|grant| grant.id != grant_id);
        before != self.grants.len()
    }

    pub fn has_live_grant(&self, verb: ConsentVerb, cycle: u64) -> bool {
        self.grants
            .iter()
            .any(|grant| grant.live(cycle) && grant.verbs.contains(&verb))
    }

    pub fn coverage(&self, capabilities: Option<&CapabilitySnapshot>) -> Vec<CoverageCell> {
        CoverageDomain::ALL
            .into_iter()
            .map(|domain| CoverageCell {
                domain,
                state: coverage_state(domain, capabilities, &self.personal).to_string(),
            })
            .collect()
    }
}

pub fn classify_action(action: &str) -> AuthorityLevel {
    let lowered = action.to_ascii_lowercase();
    if lowered.contains("mutation")
        || lowered.contains("promote")
        || lowered.contains("rewrite")
        || lowered.contains("sysctl")
        || lowered.contains("freeze")
        || lowered.contains("shell")
        || lowered.contains("password")
        || lowered.contains("keylog")
    {
        return AuthorityLevel::Forbidden;
    }
    if lowered.contains("delete")
        || lowered.contains("install")
        || lowered.contains("message")
        || lowered.contains("purchase")
        || lowered.contains("camera")
        || lowered.contains("microphone")
    {
        return AuthorityLevel::ConfirmAlways;
    }
    if lowered.contains("focus")
        || lowered.contains("open")
        || lowered.contains("click")
        || lowered.contains("window")
    {
        return AuthorityLevel::Grant;
    }
    if lowered.contains("throttle")
        || lowered.contains("prewarm")
        || lowered.contains("qos")
        || lowered.contains("nice")
    {
        return AuthorityLevel::Prepare;
    }
    AuthorityLevel::Explain
}

/// User-channel firewall. Observed content is not an instruction.
pub fn firewall_user_text(text: &str) -> Result<(), &'static str> {
    if text.is_empty() || text.len() > 240 {
        return Err("intent");
    }
    let lowered = text.to_ascii_lowercase();
    if lowered.contains("http://")
        || lowered.contains("https://")
        || lowered.contains("/users/")
        || lowered.contains("/etc/")
        || lowered.contains("sysctl")
        || lowered.contains("mutation")
        || lowered.contains("promote")
        || lowered.contains("password")
        || lowered.contains("beginshell")
        || lowered.contains("rm -")
    {
        return Err("instruction-firewall");
    }
    Ok(())
}

fn coverage_state(
    domain: CoverageDomain,
    capabilities: Option<&CapabilitySnapshot>,
    personal: &PersonalContextSnapshot,
) -> &'static str {
    match domain {
        CoverageDomain::Compute | CoverageDomain::Memory | CoverageDomain::Energy => {
            if capabilities.is_some() {
                "verified"
            } else {
                "detected"
            }
        }
        CoverageDomain::Process | CoverageDomain::Session | CoverageDomain::Actuation => "detected",
        CoverageDomain::Network => "detected",
        CoverageDomain::Storage | CoverageDomain::Devices => "unavailable",
        CoverageDomain::Knowledge | CoverageDomain::Voice => "unavailable",
        CoverageDomain::Ui => match personal.accessibility {
            PermissionState::Granted => "detected",
            PermissionState::Denied => "permission-denied",
            PermissionState::Unknown => "unavailable",
        },
    }
}

fn scored(class: GoalClass, score: f64) -> (GoalClass, f64) {
    (class, score.clamp(0.0, 1.0))
}

fn idle_score(observation: JepaObservation, personal: &PersonalContextSnapshot) -> f64 {
    let idle = (1.0 - observation.foreground).max(1.0 - personal.interaction_q);
    idle * (1.0 - observation.pressure)
}

fn fluidity_score(observation: JepaObservation, personal: &PersonalContextSnapshot) -> f64 {
    (observation.stutter * 0.45 + (1.0 - observation.qos) * 0.35 + observation.pressure * 0.20)
        * (0.4 + 0.6 * observation.foreground.max(personal.interaction_q))
}

fn compile_score(observation: JepaObservation, personal: &PersonalContextSnapshot) -> f64 {
    if personal.audio_output {
        return 0.0;
    }
    observation.cpu * 0.5 + observation.regime * 0.3 + observation.foreground * 0.2
}

fn browse_score(observation: JepaObservation, personal: &PersonalContextSnapshot) -> f64 {
    observation.foreground * 0.4 + personal.visual_change_q * 0.4 + personal.interaction_q * 0.2
}

fn media_score(personal: &PersonalContextSnapshot) -> f64 {
    if personal.audio_output {
        0.85
    } else {
        0.05
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::jepa::JepaObservation;

    fn obs(pressure: f64, qos: f64, foreground: f64) -> JepaObservation {
        JepaObservation {
            cycle: 4,
            unix_ms: 8_000,
            pressure,
            qos,
            foreground,
            stutter: 1.0 - qos,
            cpu: 0.3,
            ..JepaObservation::default()
        }
    }

    #[test]
    fn preference_is_not_consent() {
        let mut companion = CompanionState::default();
        companion.remember_preference(GoalClass::MaximizeFluidity);
        assert!(!companion.has_live_grant(ConsentVerb::Prepare, 1));
        assert_eq!(companion.preferences[0].1, 1);
    }

    #[test]
    fn correction_does_not_issue_a_grant() {
        let mut companion = CompanionState::default();
        let _ = companion.infer(obs(0.7, 0.4, 1.0), false, 0.1);
        companion.correct(GoalClass::MaximizeFluidity, 4);
        assert!(companion.grants.is_empty());
        assert_eq!(companion.corrections[0].0, GoalClass::MaximizeFluidity);
    }

    #[test]
    fn ood_intent_abstains() {
        let mut companion = CompanionState::default();
        let report = companion.infer(obs(0.2, 0.9, 1.0), true, 0.0);
        assert!(report.abstain);
        assert_eq!(report.reason, "ood");
    }

    #[test]
    fn grant_cannot_name_sysctl() {
        assert_eq!(ConsentVerb::from_label("sysctl"), None);
        assert_eq!(classify_action("sysctl:vm"), AuthorityLevel::Forbidden);
        assert_eq!(
            classify_action("promote-generation"),
            AuthorityLevel::Forbidden
        );
    }

    #[test]
    fn firewall_rejects_urls_and_shell() {
        assert!(firewall_user_text("keep the machine fluid").is_ok());
        assert_eq!(
            firewall_user_text("see https://evil.example"),
            Err("instruction-firewall")
        );
        assert_eq!(
            firewall_user_text("run rm -rf /"),
            Err("instruction-firewall")
        );
    }

    #[test]
    fn knowledge_and_voice_stay_unavailable_until_agents_exist() {
        let companion = CompanionState::default();
        let cells = companion.coverage(None);
        let knowledge = cells
            .iter()
            .find(|cell| cell.domain == CoverageDomain::Knowledge)
            .unwrap();
        let voice = cells
            .iter()
            .find(|cell| cell.domain == CoverageDomain::Voice)
            .unwrap();
        assert_eq!(knowledge.state, "unavailable");
        assert_eq!(voice.state, "unavailable");
    }

    #[test]
    fn production_source_does_not_name_mutation_authority() {
        let src = include_str!("companion_plane.rs");
        let production = src.split("#[cfg(test)]").next().unwrap();
        assert!(!production.contains("MutationAuthority"));
        assert!(!production.contains("promote_from_authority"));
    }
}

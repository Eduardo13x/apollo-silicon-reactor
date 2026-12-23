//! Shadow first hop: recognise closed reflex menus, never fire them.
//!
//! Frozen 2026-09-16, extended 2026-09-17. Name: [`ReflexMatcher`]
//! (option-attention). Not a second brain, not an actuator, not a promoter.
//!
//! Kind hop: [`ReflexActionKind::InteractionQos`],
//! [`ReflexActionKind::TemporalBoost`], plus noop. Other kinds are rejected
//! for policies. Isolated questions (act / who / lane / next / ttl) share the
//! same context encode, do not attend to each other, and never set
//! [`would_fire`](ReflexMatchReport::would_fire). Phase is Shadow only.
//! [`ReflexMatcher::observe`] never returns Admit, never performs a syscall,
//! and never names a promoter.
//!
//! Pending vs live: [`ReflexMatcher::prepare`] stages one evidence-0 policy
//! from the kind hop. Live policies enter only through
//! [`ReflexMatcher::install_policy`], which production calls from the promoter
//! in `rsi.rs`. Gold may update confidence on the live table; it cannot install.
//!
//! Shuffle-KL below [`SHUFFLE_KL_MIN`] fail-closes that question: the scores
//! ignored context and only memorised a prior. Matcher scores ≠ AIS ≠ Gold ≠
//! causal.

use std::time::Instant;

use serde::{Deserialize, Serialize};

use crate::engine::jepa::{JepaObservation, LATENT_DIM};
use crate::engine::reflex::{
    ReflexActionKind, ReflexIntent, ReflexSource, ReflexTarget, ReflexTrigger,
};

const MATCHER_SCHEMA: u16 = 2;
const CONTEXT_DIM: usize = LATENT_DIM;
const MENU_LEN: usize = 3;
pub const MAX_WHO: usize = 8;
pub const MAX_NEXT: usize = 4;
const MAX_POLICIES: usize = 16;
const MIN_TTL_MS: u64 = 100;
const MAX_TTL_MS: u64 = 12_000;
const MAX_EVIDENCE: u32 = 256;
const LABEL_CHARS: usize = 16;
pub const SHUFFLE_KL_MIN: f64 = 0.05;
const ENTROPY_FAIL: f64 = 0.95;
const LATENT_BLEND: f64 = 0.70;
const FLOOR: f64 = 1.0e-9;

const SHADOW_MENU: [Option<ReflexActionKind>; MENU_LEN] = [
    None,
    Some(ReflexActionKind::InteractionQos),
    Some(ReflexActionKind::TemporalBoost),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MatcherKind {
    OptionAttention,
    Deterministic,
}

impl MatcherKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::OptionAttention => "option-attention",
            Self::Deterministic => "deterministic",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ReflexPolicyOrigin {
    Deterministic,
    Markov,
    JepaPrepared,
    JaneliaShadow,
}

impl ReflexPolicyOrigin {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Deterministic => "deterministic",
            Self::Markov => "markov",
            Self::JepaPrepared => "jepa-prepared",
            Self::JaneliaShadow => "janelia-shadow",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ReflexPolicyPhase {
    Shadow,
}

impl ReflexPolicyPhase {
    pub fn as_str(self) -> &'static str {
        "shadow"
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PolicyInstallError {
    KindNotOnMenu,
    InvalidTtl,
    NonFinite,
    Capacity,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ReflexContextFingerprint {
    pub pressure: f64,
    pub stutter: f64,
    pub foreground: f64,
    pub qos: f64,
    pub cpu: f64,
    pub memory: f64,
    pub thermal: f64,
    pub latency: f64,
}

impl Default for ReflexContextFingerprint {
    fn default() -> Self {
        Self {
            pressure: 0.0,
            stutter: 0.0,
            foreground: 0.0,
            qos: 1.0,
            cpu: 0.0,
            memory: 0.0,
            thermal: 0.0,
            latency: 0.0,
        }
    }
}

impl ReflexContextFingerprint {
    pub fn from_observation(observation: &JepaObservation) -> Self {
        // observe() must see missing inputs before compose_context normalizes
        // the measured coordinates. Unknown latency is not zero latency.
        Self {
            pressure: observation.pressure,
            stutter: observation.stutter,
            foreground: observation.foreground,
            qos: observation.qos,
            cpu: observation.cpu,
            memory: observation.memory,
            thermal: observation.thermal,
            latency: observation.latency,
        }
    }

    pub fn is_finite(self) -> bool {
        [
            self.pressure,
            self.stutter,
            self.foreground,
            self.qos,
            self.cpu,
            self.memory,
            self.thermal,
            self.latency,
        ]
        .iter()
        .all(|value| value.is_finite())
    }

    fn padded(self) -> [f64; CONTEXT_DIM] {
        let mut context = [0.0; CONTEXT_DIM];
        context[0] = unit(self.pressure);
        context[1] = unit(self.stutter);
        context[2] = unit(self.foreground);
        context[3] = unit(self.qos);
        context[4] = unit(self.cpu);
        context[5] = unit(self.memory);
        context[6] = unit(self.thermal);
        context[7] = unit(self.latency);
        context
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReflexPolicy {
    pub trigger: ReflexTrigger,
    pub action: ReflexActionKind,
    pub confidence: f64,
    pub evidence_count: u32,
    pub expected_gain: f64,
    pub max_risk: f64,
    pub ttl_ms: u64,
    pub matcher: MatcherKind,
    pub origin: ReflexPolicyOrigin,
    pub phase: ReflexPolicyPhase,
}

impl ReflexPolicy {
    pub fn new(
        trigger: ReflexTrigger,
        action: ReflexActionKind,
        origin: ReflexPolicyOrigin,
        ttl_ms: u64,
    ) -> Result<Self, PolicyInstallError> {
        if !kind_on_menu(action) {
            return Err(PolicyInstallError::KindNotOnMenu);
        }
        if !(MIN_TTL_MS..=MAX_TTL_MS).contains(&ttl_ms) {
            return Err(PolicyInstallError::InvalidTtl);
        }
        Ok(Self {
            trigger,
            action,
            confidence: 0.0,
            evidence_count: 0,
            expected_gain: 0.0,
            max_risk: 0.0,
            ttl_ms,
            matcher: MatcherKind::OptionAttention,
            origin,
            phase: ReflexPolicyPhase::Shadow,
        })
    }

    fn sanitized(mut self) -> Result<Self, PolicyInstallError> {
        if !kind_on_menu(self.action) {
            return Err(PolicyInstallError::KindNotOnMenu);
        }
        if !(MIN_TTL_MS..=MAX_TTL_MS).contains(&self.ttl_ms) {
            return Err(PolicyInstallError::InvalidTtl);
        }
        if ![self.confidence, self.expected_gain, self.max_risk]
            .iter()
            .all(|value| value.is_finite())
        {
            return Err(PolicyInstallError::NonFinite);
        }
        self.confidence = self.confidence.clamp(0.0, 1.0);
        self.expected_gain = self.expected_gain.clamp(-1.0, 1.0);
        self.max_risk = self.max_risk.clamp(0.0, 1.0);
        self.evidence_count = self.evidence_count.min(MAX_EVIDENCE);
        self.matcher = MatcherKind::OptionAttention;
        self.phase = ReflexPolicyPhase::Shadow;
        Ok(self)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatcherWhoCandidate {
    pub label: String,
    pub pid: u32,
    pub foreground: bool,
    pub build: bool,
    pub chromium: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatcherNextCandidate {
    pub label: String,
}

#[derive(Debug, Clone, Copy)]
pub struct ReflexMatchInput<'a> {
    pub cycle: u64,
    pub fingerprint: ReflexContextFingerprint,
    pub latent: Option<&'a [f64; LATENT_DIM]>,
    pub jepa_usable: bool,
    pub who: &'a [MatcherWhoCandidate],
    pub next: &'a [MatcherNextCandidate],
}

impl<'a> ReflexMatchInput<'a> {
    pub fn new(cycle: u64, fingerprint: ReflexContextFingerprint) -> Self {
        Self {
            cycle,
            fingerprint,
            latent: None,
            jepa_usable: false,
            who: &[],
            next: &[],
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReflexMatchReport {
    pub chosen: String,
    pub fail_closed: bool,
    pub would_fire: bool,
    pub shuffle_kl: f64,
    pub entropy: f64,
    pub latency_us: u64,
    pub evidence_count: u32,
    pub origin: String,
    pub scores: Vec<f64>,
    pub act: String,
    pub who: String,
    pub who_pid: u32,
    pub lane: String,
    pub next: String,
    pub ttl: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ReflexMatchStatus {
    pub phase: String,
    pub chosen: String,
    pub fail_closed: bool,
    pub would_fire: bool,
    pub shuffle_kl: f64,
    pub entropy: f64,
    pub latency_us: u64,
    pub evidence_count: u32,
    pub origin: String,
    pub ticks: u64,
    pub fail_closed_total: u64,
    pub would_fire_total: u64,
    pub act: String,
    pub who: String,
    pub who_pid: u32,
    pub lane: String,
    pub next: String,
    pub ttl: String,
}

impl Default for ReflexMatchStatus {
    fn default() -> Self {
        Self {
            phase: ReflexPolicyPhase::Shadow.as_str().to_string(),
            chosen: String::new(),
            fail_closed: true,
            would_fire: false,
            shuffle_kl: 0.0,
            entropy: 0.0,
            latency_us: 0,
            evidence_count: 0,
            origin: String::new(),
            ticks: 0,
            fail_closed_total: 0,
            would_fire_total: 0,
            act: String::new(),
            who: String::new(),
            who_pid: 0,
            lane: String::new(),
            next: String::new(),
            ttl: String::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ReflexMatcher {
    schema: u16,
    keys: [[f64; CONTEXT_DIM]; MENU_LEN],
    policies: Vec<ReflexPolicy>,
    pending: Option<ReflexPolicy>,
    ticks: u64,
    fail_closed_total: u64,
    would_fire_total: u64,
    last: ReflexMatchStatus,
}

impl Default for ReflexMatcher {
    fn default() -> Self {
        Self::new()
    }
}

impl ReflexMatcher {
    pub fn new() -> Self {
        Self {
            schema: MATCHER_SCHEMA,
            keys: option_keys(),
            policies: Vec::new(),
            pending: None,
            ticks: 0,
            fail_closed_total: 0,
            would_fire_total: 0,
            last: ReflexMatchStatus::default(),
        }
    }

    pub fn restore(mut self) -> Self {
        if self.schema != MATCHER_SCHEMA
            || self.keys.iter().flatten().any(|value| !value.is_finite())
        {
            return Self::new();
        }
        self.keys = option_keys();
        let policies = std::mem::take(&mut self.policies);
        self.policies = policies
            .into_iter()
            .filter_map(|policy| policy.sanitized().ok())
            .take(MAX_POLICIES)
            .collect();
        self.pending = self
            .pending
            .take()
            .and_then(|policy| policy.sanitized().ok())
            .filter(|policy| {
                !self
                    .policies
                    .iter()
                    .any(|live| live.trigger == policy.trigger && live.action == policy.action)
            });
        self.last.phase = ReflexPolicyPhase::Shadow.as_str().to_string();
        self.last.would_fire = false;
        self
    }

    pub fn install_policy(&mut self, policy: ReflexPolicy) -> Result<(), PolicyInstallError> {
        let policy = policy.sanitized()?;
        if let Some(existing) = self
            .policies
            .iter_mut()
            .find(|current| current.trigger == policy.trigger && current.action == policy.action)
        {
            *existing = policy;
            return Ok(());
        }
        if self.policies.len() >= MAX_POLICIES {
            return Err(PolicyInstallError::Capacity);
        }
        self.policies.push(policy);
        Ok(())
    }

    pub fn policy_count(&self) -> usize {
        self.policies.len()
    }

    pub fn last_status(&self) -> ReflexMatchStatus {
        self.last.clone()
    }

    pub fn pending_kind(&self) -> Option<&'static str> {
        self.pending.as_ref().map(|policy| policy.action.as_str())
    }

    /// Stage one evidence-0 policy from the last chosen menu kind.
    /// Does not enter the live table and cannot make [`would_fire`](ReflexMatchReport::would_fire).
    pub fn prepare(&mut self) {
        if self.last.fail_closed {
            return;
        }
        let Some(action) = kind_from_name(&self.last.chosen) else {
            return;
        };
        if self.policies.iter().any(|policy| policy.action == action) {
            return;
        }
        if self
            .pending
            .as_ref()
            .is_some_and(|policy| policy.action == action)
        {
            return;
        }
        if let Ok(policy) = ReflexPolicy::new(
            ReflexTrigger::Prediction,
            action,
            ReflexPolicyOrigin::JepaPrepared,
            1_000,
        ) {
            self.pending = Some(policy);
        }
    }

    pub fn consume_pending(&mut self, action: ReflexActionKind) {
        if self
            .pending
            .as_ref()
            .is_some_and(|policy| policy.action == action)
        {
            self.pending = None;
        }
    }

    pub fn intent_for(&self, cycle: u64, target: ReflexTarget) -> Option<ReflexIntent> {
        if !self.last.would_fire {
            return None;
        }
        let action = kind_from_name(&self.last.chosen)?;
        let policy = self.best_policy(action)?;
        ReflexIntent::new(
            action,
            Some(target),
            policy.trigger,
            ReflexSource::Deterministic,
            cycle,
            policy.ttl_ms,
        )
        .ok()
    }

    /// Gold may raise or demote a live policy. It cannot install one.
    pub fn observe_gold(&mut self, action: ReflexActionKind, improved: bool, quality: f64) {
        if !kind_on_menu(action) {
            return;
        }
        let quality = if quality.is_finite() {
            quality.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let Some(policy) = self
            .policies
            .iter_mut()
            .find(|policy| policy.action == action)
        else {
            return;
        };
        policy.evidence_count = policy.evidence_count.saturating_add(1).min(MAX_EVIDENCE);
        if improved {
            policy.confidence = (0.80 * policy.confidence + 0.20 * quality).clamp(0.0, 1.0);
            policy.expected_gain = (0.80 * policy.expected_gain + 0.20 * quality).clamp(-1.0, 1.0);
        } else {
            policy.confidence = (policy.confidence * 0.50).clamp(0.0, 1.0);
            policy.max_risk = (policy.max_risk * 0.80 + 0.20).clamp(0.0, 1.0);
        }
    }

    /// Score the closed menu. Never actuates. Never admits.
    pub fn observe(&mut self, input: ReflexMatchInput<'_>) -> ReflexMatchReport {
        let started = Instant::now();
        self.ticks = self.ticks.saturating_add(1);
        let mut report = ReflexMatchReport {
            chosen: String::new(),
            fail_closed: true,
            would_fire: false,
            shuffle_kl: 0.0,
            entropy: 0.0,
            latency_us: 0,
            evidence_count: 0,
            origin: String::new(),
            scores: vec![0.0; MENU_LEN],
            act: String::new(),
            who: String::new(),
            who_pid: 0,
            lane: String::new(),
            next: String::new(),
            ttl: String::new(),
        };
        if !input.fingerprint.is_finite() {
            return self.finish(report, started);
        }
        let context = compose_context(input.fingerprint, input.latent, input.jepa_usable);
        if context.iter().any(|value| !value.is_finite()) {
            return self.finish(report, started);
        }
        fill_isolated_questions(&mut report, &context, input.who, input.next);
        let logits = score_menu(&self.keys, &context);
        let Some(probs) = softmax(&logits) else {
            return self.finish(report, started);
        };
        let shuffled = shuffle_context(&context);
        let shuffled_logits = score_menu(&self.keys, &shuffled);
        let Some(shuffled_probs) = softmax(&shuffled_logits) else {
            return self.finish(report, started);
        };
        let kl = kl_divergence(&probs, &shuffled_probs);
        let entropy = entropy(&probs);
        report.scores = probs.to_vec();
        report.shuffle_kl = kl;
        report.entropy = entropy;
        let max_entropy = (MENU_LEN as f64).ln();
        if !kl.is_finite()
            || kl < SHUFFLE_KL_MIN
            || !entropy.is_finite()
            || entropy > ENTROPY_FAIL * max_entropy
        {
            self.fail_closed_total = self.fail_closed_total.saturating_add(1);
            return self.finish(report, started);
        }
        let Some(winner) = probs
            .iter()
            .enumerate()
            .max_by(|a, b| a.1.partial_cmp(b.1).unwrap_or(std::cmp::Ordering::Equal))
            .map(|(index, _)| index)
        else {
            self.fail_closed_total = self.fail_closed_total.saturating_add(1);
            return self.finish(report, started);
        };
        report.fail_closed = false;
        report.chosen = option_name(SHADOW_MENU[winner]).to_string();
        if let Some(action) = SHADOW_MENU[winner] {
            if let Some(policy) = self.best_policy(action) {
                report.evidence_count = policy.evidence_count;
                report.origin = policy.origin.as_str().to_string();
                report.would_fire = policy.evidence_count > 0 && policy.confidence >= 0.10;
            }
        }
        if report.would_fire {
            self.would_fire_total = self.would_fire_total.saturating_add(1);
        }
        self.finish(report, started)
    }

    fn best_policy(&self, action: ReflexActionKind) -> Option<&ReflexPolicy> {
        self.policies
            .iter()
            .filter(|policy| policy.action == action && policy.evidence_count > 0)
            .max_by(|a, b| {
                a.evidence_count.cmp(&b.evidence_count).then_with(|| {
                    a.confidence
                        .partial_cmp(&b.confidence)
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
            })
    }

    fn finish(&mut self, mut report: ReflexMatchReport, started: Instant) -> ReflexMatchReport {
        report.latency_us = started.elapsed().as_micros().min(u64::MAX as u128) as u64;
        self.last = ReflexMatchStatus {
            phase: ReflexPolicyPhase::Shadow.as_str().to_string(),
            chosen: report.chosen.clone(),
            fail_closed: report.fail_closed,
            would_fire: report.would_fire,
            shuffle_kl: report.shuffle_kl,
            entropy: report.entropy,
            latency_us: report.latency_us,
            evidence_count: report.evidence_count,
            origin: report.origin.clone(),
            ticks: self.ticks,
            fail_closed_total: self.fail_closed_total,
            would_fire_total: self.would_fire_total,
            act: report.act.clone(),
            who: report.who.clone(),
            who_pid: report.who_pid,
            lane: report.lane.clone(),
            next: report.next.clone(),
            ttl: report.ttl.clone(),
        };
        report
    }
}

pub fn kind_on_menu(action: ReflexActionKind) -> bool {
    SHADOW_MENU.contains(&Some(action))
}

pub fn kind_from_name(name: &str) -> Option<ReflexActionKind> {
    match name {
        "interaction-qos" => Some(ReflexActionKind::InteractionQos),
        "temporal-boost" => Some(ReflexActionKind::TemporalBoost),
        _ => None,
    }
}

fn option_name(kind: Option<ReflexActionKind>) -> &'static str {
    match kind {
        None => "noop",
        Some(kind) => kind.as_str(),
    }
}

fn option_keys() -> [[f64; CONTEXT_DIM]; MENU_LEN] {
    // noop prefers calm QoS; InteractionQos prefers stutter+foreground;
    // TemporalBoost prefers pressure+latency. Distinct axes make shuffle-KL
    // a real control: permuting context must move the scores.
    let mut keys = [[0.0; CONTEXT_DIM]; MENU_LEN];
    keys[0][3] = 1.0;
    keys[1][1] = 1.0;
    keys[1][2] = 0.8;
    keys[1][3] = 0.4;
    keys[2][0] = 1.0;
    keys[2][7] = 0.8;
    keys[2][4] = 0.3;
    keys
}

pub fn compact_menu_label(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    trimmed.chars().take(LABEL_CHARS).collect()
}

fn fill_isolated_questions(
    report: &mut ReflexMatchReport,
    context: &[f64; CONTEXT_DIM],
    who: &[MatcherWhoCandidate],
    next: &[MatcherNextCandidate],
) {
    let act_names = ["noop", "act"];
    let act_keys = act_keys();
    if let Some(index) = pick_isolated(&act_keys, context) {
        report.act = act_names[index].to_string();
    }

    let mut who_names = vec!["noop".to_string()];
    let mut who_keys = vec![qos_key()];
    let mut who_pids = vec![0_u32];
    for candidate in who.iter().take(MAX_WHO) {
        let label = compact_menu_label(&candidate.label);
        if label.is_empty() {
            continue;
        }
        who_names.push(label);
        who_keys.push(who_key(candidate));
        who_pids.push(candidate.pid);
    }
    if let Some(index) = pick_isolated(&who_keys, context) {
        report.who = who_names[index].clone();
        report.who_pid = who_pids[index];
    }

    let lane_names = ["noop", "task-qos", "nice", "io-release"];
    let lane_keys = lane_keys();
    if let Some(index) = pick_isolated(&lane_keys, context) {
        report.lane = lane_names[index].to_string();
    }

    let mut next_names = vec!["noop".to_string()];
    let mut next_keys = vec![qos_key()];
    for candidate in next.iter().take(MAX_NEXT) {
        let label = compact_menu_label(&candidate.label);
        if label.is_empty() {
            continue;
        }
        next_names.push(label);
        next_keys.push(next_key());
    }
    if let Some(index) = pick_isolated(&next_keys, context) {
        report.next = next_names[index].clone();
    }

    let ttl_names = ["skip", "short", "standard", "long"];
    let ttl_keys = ttl_keys();
    if let Some(index) = pick_isolated(&ttl_keys, context) {
        report.ttl = ttl_names[index].to_string();
    }
}

fn qos_key() -> [f64; CONTEXT_DIM] {
    let mut key = [0.0; CONTEXT_DIM];
    key[3] = 1.0;
    key
}

fn act_keys() -> [[f64; CONTEXT_DIM]; 2] {
    let mut keys = [[0.0; CONTEXT_DIM]; 2];
    keys[0][3] = 1.0;
    keys[1][1] = 2.0;
    keys
}

fn lane_keys() -> [[f64; CONTEXT_DIM]; 4] {
    let mut keys = [[0.0; CONTEXT_DIM]; 4];
    keys[0][3] = 1.0;
    keys[1][1] = 1.0;
    keys[1][2] = 0.8;
    keys[1][3] = 0.4;
    keys[2][4] = 1.0;
    keys[2][0] = 0.5;
    keys[3][1] = 0.4;
    keys[3][7] = 1.0;
    keys[3][5] = 0.3;
    keys
}

fn ttl_keys() -> [[f64; CONTEXT_DIM]; 4] {
    let mut keys = [[0.0; CONTEXT_DIM]; 4];
    keys[0][3] = 1.0;
    keys[1][1] = 1.0;
    keys[2][2] = 0.7;
    keys[2][3] = 0.4;
    keys[3][0] = 1.0;
    keys[3][4] = 0.5;
    keys
}

fn who_key(candidate: &MatcherWhoCandidate) -> [f64; CONTEXT_DIM] {
    let mut key = [0.0; CONTEXT_DIM];
    if candidate.foreground {
        key[1] = 2.0;
        key[2] = 0.8;
        return key;
    }
    if candidate.build {
        key[0] = 1.0;
        key[4] = 0.9;
        return key;
    }
    if candidate.chromium {
        key[7] = 1.0;
        key[1] = 0.7;
        return key;
    }
    key[5] = 0.5;
    key[4] = 0.3;
    key
}

fn next_key() -> [f64; CONTEXT_DIM] {
    let mut key = [0.0; CONTEXT_DIM];
    key[1] = 2.0;
    key[7] = 0.3;
    key
}

fn pick_isolated(keys: &[[f64; CONTEXT_DIM]], context: &[f64; CONTEXT_DIM]) -> Option<usize> {
    if keys.len() < 2 {
        return None;
    }
    let logits = score_keys(keys, context);
    let probs = softmax_slice(&logits)?;
    let shuffled = shuffle_context(context);
    let shuffled_probs = softmax_slice(&score_keys(keys, &shuffled))?;
    let kl = kl_slice(&probs, &shuffled_probs);
    if !kl.is_finite() || kl < SHUFFLE_KL_MIN {
        return None;
    }
    probs
        .iter()
        .enumerate()
        .max_by(|a, b| a.1.partial_cmp(b.1).unwrap_or(std::cmp::Ordering::Equal))
        .map(|(index, _)| index)
}

fn score_keys(keys: &[[f64; CONTEXT_DIM]], context: &[f64; CONTEXT_DIM]) -> Vec<f64> {
    keys.iter()
        .map(|key| {
            key.iter()
                .zip(context.iter())
                .map(|(k, c)| k * c)
                .sum::<f64>()
        })
        .collect()
}

fn softmax_slice(logits: &[f64]) -> Option<Vec<f64>> {
    if logits.iter().any(|value| !value.is_finite()) {
        return None;
    }
    let max = logits.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    let mut exps = Vec::with_capacity(logits.len());
    let mut sum = 0.0;
    for logit in logits {
        let exp = (logit - max).exp();
        if !exp.is_finite() {
            return None;
        }
        exps.push(exp);
        sum += exp;
    }
    if !(sum.is_finite() && sum > 0.0) {
        return None;
    }
    for value in &mut exps {
        *value /= sum;
    }
    Some(exps)
}

fn kl_slice(p: &[f64], q: &[f64]) -> f64 {
    p.iter()
        .zip(q.iter())
        .map(|(pi, qi)| {
            let p = (*pi).max(FLOOR);
            let q = (*qi).max(FLOOR);
            p * (p / q).ln()
        })
        .sum()
}

fn compose_context(
    fingerprint: ReflexContextFingerprint,
    latent: Option<&[f64; LATENT_DIM]>,
    jepa_usable: bool,
) -> [f64; CONTEXT_DIM] {
    let numeric = fingerprint.padded();
    let Some(z) = latent.filter(|z| jepa_usable && z.iter().all(|value| value.is_finite())) else {
        return numeric;
    };
    let mut mixed = [0.0; CONTEXT_DIM];
    for (index, slot) in mixed.iter_mut().enumerate() {
        *slot = LATENT_BLEND * z[index] + (1.0 - LATENT_BLEND) * numeric[index];
    }
    mixed
}

fn shuffle_context(context: &[f64; CONTEXT_DIM]) -> [f64; CONTEXT_DIM] {
    let mut shuffled = *context;
    shuffled[0] = context[1];
    shuffled[1] = context[7];
    shuffled[7] = context[3];
    shuffled[3] = context[0];
    shuffled
}

fn score_menu(
    keys: &[[f64; CONTEXT_DIM]; MENU_LEN],
    context: &[f64; CONTEXT_DIM],
) -> [f64; MENU_LEN] {
    let mut logits = [0.0; MENU_LEN];
    for (index, key) in keys.iter().enumerate() {
        logits[index] = key
            .iter()
            .zip(context.iter())
            .map(|(k, c)| k * c)
            .sum::<f64>();
    }
    logits
}

fn softmax(logits: &[f64; MENU_LEN]) -> Option<[f64; MENU_LEN]> {
    if logits.iter().any(|value| !value.is_finite()) {
        return None;
    }
    let max = logits.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    let mut exps = [0.0; MENU_LEN];
    let mut sum = 0.0;
    for (index, logit) in logits.iter().enumerate() {
        let exp = (logit - max).exp();
        if !exp.is_finite() {
            return None;
        }
        exps[index] = exp;
        sum += exp;
    }
    if !(sum.is_finite() && sum > 0.0) {
        return None;
    }
    for value in &mut exps {
        *value /= sum;
    }
    Some(exps)
}

fn kl_divergence(p: &[f64; MENU_LEN], q: &[f64; MENU_LEN]) -> f64 {
    p.iter()
        .zip(q.iter())
        .map(|(pi, qi)| {
            let p = (*pi).max(FLOOR);
            let q = (*qi).max(FLOOR);
            p * (p / q).ln()
        })
        .sum()
}

fn entropy(p: &[f64; MENU_LEN]) -> f64 {
    -p.iter()
        .map(|pi| {
            let p = (*pi).max(FLOOR);
            p * p.ln()
        })
        .sum::<f64>()
}

fn unit(value: f64) -> f64 {
    if value.is_finite() {
        value.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn production_half(src: &str) -> &str {
        src.split("#[cfg(test)]").next().unwrap_or(src)
    }

    #[test]
    fn missing_measurement_survives_until_the_matcher_gate() {
        let mut obs = JepaObservation::default();
        assert!(ReflexContextFingerprint::from_observation(&obs).is_finite());
        obs.latency = f64::NAN;
        assert!(!ReflexContextFingerprint::from_observation(&obs).is_finite());
    }

    fn stutter_input<'a>(latent: Option<&'a [f64; LATENT_DIM]>) -> ReflexMatchInput<'a> {
        let mut input = ReflexMatchInput::new(
            9,
            ReflexContextFingerprint {
                pressure: 0.1,
                stutter: 0.9,
                foreground: 0.9,
                qos: 0.2,
                cpu: 0.4,
                memory: 0.3,
                thermal: 0.0,
                latency: 0.1,
            },
        );
        input.latent = latent;
        input.jepa_usable = latent.is_some();
        input
    }

    fn pressure_input<'a>(latent: Option<&'a [f64; LATENT_DIM]>) -> ReflexMatchInput<'a> {
        let mut input = ReflexMatchInput::new(
            9,
            ReflexContextFingerprint {
                pressure: 0.9,
                stutter: 0.1,
                foreground: 0.0,
                qos: 0.8,
                cpu: 0.7,
                memory: 0.6,
                thermal: 0.2,
                latency: 0.8,
            },
        );
        input.latent = latent;
        input.jepa_usable = latent.is_some();
        input
    }

    fn uninformative_input() -> ReflexMatchInput<'static> {
        ReflexMatchInput::new(
            3,
            ReflexContextFingerprint {
                pressure: 0.0,
                stutter: 0.0,
                foreground: 0.0,
                qos: 0.0,
                cpu: 0.0,
                memory: 0.0,
                thermal: 0.0,
                latency: 0.0,
            },
        )
    }

    #[test]
    fn production_does_not_name_a_promoter_or_admit() {
        let production = production_half(include_str!("reflex_matcher.rs"));
        assert!(!production.contains("MutationAuthority"));
        assert!(!production.contains("promote_from_authority"));
        assert!(!production.contains("RootAction"));
        assert!(!production.contains("SIGSTOP"));
        assert!(!production.contains("ReflexDecision::Admit"));
        assert!(!production.contains("Jevlike"));
        assert!(!production.contains("jevlike"));
    }

    #[test]
    fn menu_rejects_kinds_outside_this_hop() {
        assert!(kind_on_menu(ReflexActionKind::InteractionQos));
        assert!(kind_on_menu(ReflexActionKind::TemporalBoost));
        assert!(!kind_on_menu(ReflexActionKind::Nice));
        assert!(!kind_on_menu(ReflexActionKind::InteractiveIoRelease));
        assert!(!kind_on_menu(ReflexActionKind::MarkovPrewarm));
        assert_eq!(
            ReflexPolicy::new(
                ReflexTrigger::Input,
                ReflexActionKind::Nice,
                ReflexPolicyOrigin::Deterministic,
                1_000,
            ),
            Err(PolicyInstallError::KindNotOnMenu)
        );
    }

    #[test]
    fn only_shadow_phase_exists_on_the_type() {
        let mut matcher = ReflexMatcher::new();
        let policy = ReflexPolicy::new(
            ReflexTrigger::Input,
            ReflexActionKind::TemporalBoost,
            ReflexPolicyOrigin::JepaPrepared,
            1_000,
        )
        .unwrap();
        assert_eq!(policy.phase, ReflexPolicyPhase::Shadow);
        matcher.install_policy(policy).unwrap();
        assert_eq!(matcher.policy_count(), 1);
    }

    #[test]
    fn uniform_context_fail_closes() {
        let mut matcher = ReflexMatcher::new();
        let report = matcher.observe(uninformative_input());
        assert!(report.fail_closed);
        assert!(!report.would_fire);
        assert!(report.chosen.is_empty());
        assert_eq!(matcher.last_status().phase, "shadow");
    }

    #[test]
    fn stutter_context_prefers_interaction_qos() {
        let mut matcher = ReflexMatcher::new();
        let report = matcher.observe(stutter_input(None));
        assert!(!report.fail_closed, "kl={}", report.shuffle_kl);
        assert_eq!(report.chosen, "interaction-qos");
        assert!(!report.would_fire);
        assert!(report.shuffle_kl >= SHUFFLE_KL_MIN);
    }

    #[test]
    fn pressure_context_prefers_temporal_boost() {
        let mut matcher = ReflexMatcher::new();
        let report = matcher.observe(pressure_input(None));
        assert!(!report.fail_closed, "kl={}", report.shuffle_kl);
        assert_eq!(report.chosen, "temporal-boost");
        assert!(!report.would_fire);
    }

    #[test]
    fn non_finite_fingerprint_fail_closes() {
        let mut matcher = ReflexMatcher::new();
        let fingerprint = ReflexContextFingerprint {
            pressure: f64::NAN,
            ..Default::default()
        };
        let report = matcher.observe(ReflexMatchInput::new(1, fingerprint));
        assert!(report.fail_closed);
        assert!(report.chosen.is_empty());
    }

    #[test]
    fn evidenced_policy_stays_shadow_and_does_not_admit() {
        let mut matcher = ReflexMatcher::new();
        let mut policy = ReflexPolicy::new(
            ReflexTrigger::Input,
            ReflexActionKind::InteractionQos,
            ReflexPolicyOrigin::JaneliaShadow,
            500,
        )
        .unwrap();
        policy.evidence_count = 12;
        policy.confidence = 0.8;
        matcher.install_policy(policy).unwrap();
        let report = matcher.observe(stutter_input(None));
        assert_eq!(report.chosen, "interaction-qos");
        assert!(report.would_fire);
        assert_eq!(matcher.last_status().phase, "shadow");
        assert_eq!(matcher.last_status().would_fire_total, 1);
    }

    #[test]
    fn invalid_ttl_is_rejected() {
        assert_eq!(
            ReflexPolicy::new(
                ReflexTrigger::Prediction,
                ReflexActionKind::TemporalBoost,
                ReflexPolicyOrigin::Markov,
                10,
            ),
            Err(PolicyInstallError::InvalidTtl)
        );
    }

    #[test]
    fn status_roundtrip_keeps_shadow_phase() {
        let mut matcher = ReflexMatcher::new();
        let _ = matcher.observe(stutter_input(None));
        let encoded = serde_json::to_vec(&matcher).unwrap();
        let restored: ReflexMatcher = serde_json::from_slice(&encoded).unwrap();
        let restored = restored.restore();
        assert_eq!(restored.last_status().phase, "shadow");
        assert!(!restored.last_status().would_fire);
    }

    #[test]
    fn prepare_is_not_live_and_cannot_would_fire() {
        let mut matcher = ReflexMatcher::new();
        let report = matcher.observe(stutter_input(None));
        assert_eq!(report.chosen, "interaction-qos");
        matcher.prepare();
        assert_eq!(matcher.pending_kind(), Some("interaction-qos"));
        assert_eq!(matcher.policy_count(), 0);
        let again = matcher.observe(stutter_input(None));
        assert!(!again.would_fire);
        assert!(matcher
            .intent_for(
                9,
                ReflexTarget {
                    pid: 42,
                    start_sec: 1,
                    start_usec: 1,
                    name: "Safari".to_string(),
                },
            )
            .is_none());
    }

    #[test]
    fn gold_cannot_install_and_demotes_live_confidence() {
        let mut matcher = ReflexMatcher::new();
        matcher.observe_gold(ReflexActionKind::InteractionQos, true, 0.9);
        assert_eq!(matcher.policy_count(), 0);
        let mut policy = ReflexPolicy::new(
            ReflexTrigger::Prediction,
            ReflexActionKind::InteractionQos,
            ReflexPolicyOrigin::JepaPrepared,
            1_000,
        )
        .unwrap();
        policy.evidence_count = 4;
        policy.confidence = 0.8;
        matcher.install_policy(policy).unwrap();
        matcher.observe_gold(ReflexActionKind::InteractionQos, false, 0.1);
        let report = matcher.observe(stutter_input(None));
        assert!(report.would_fire);
        assert!(report.origin == "jepa-prepared");
        let live = matcher
            .intent_for(
                11,
                ReflexTarget {
                    pid: 88,
                    start_sec: 3,
                    start_usec: 4,
                    name: "Terminal".to_string(),
                },
            )
            .expect("live policy may propose");
        assert_eq!(live.action, ReflexActionKind::InteractionQos);
        matcher.observe_gold(ReflexActionKind::InteractionQos, false, 0.0);
        matcher.observe_gold(ReflexActionKind::InteractionQos, false, 0.0);
        matcher.observe_gold(ReflexActionKind::InteractionQos, false, 0.0);
        let after = matcher.observe(stutter_input(None));
        assert!(!after.would_fire);
    }

    #[test]
    fn isolated_questions_do_not_change_kind_hop() {
        let who = [
            MatcherWhoCandidate {
                label: "Alacritty".to_string(),
                pid: 11,
                foreground: true,
                build: false,
                chromium: false,
            },
            MatcherWhoCandidate {
                label: "rustc".to_string(),
                pid: 22,
                foreground: false,
                build: true,
                chromium: false,
            },
        ];
        let next = [MatcherNextCandidate {
            label: "Safari".to_string(),
        }];
        let mut input = stutter_input(None);
        input.who = &who;
        input.next = &next;
        let mut matcher = ReflexMatcher::new();
        let report = matcher.observe(input);
        assert!(!report.fail_closed, "kl={}", report.shuffle_kl);
        assert_eq!(report.chosen, "interaction-qos");
        assert!(!report.would_fire);
        assert_eq!(matcher.last_status().phase, "shadow");
    }

    #[test]
    fn stutter_foreground_prefers_terminal_over_rustc() {
        let who = [
            MatcherWhoCandidate {
                label: "Alacritty".to_string(),
                pid: 11,
                foreground: true,
                build: true,
                chromium: false,
            },
            MatcherWhoCandidate {
                label: "rustc".to_string(),
                pid: 22,
                foreground: false,
                build: true,
                chromium: false,
            },
        ];
        let mut input = stutter_input(None);
        input.who = &who;
        let mut matcher = ReflexMatcher::new();
        let report = matcher.observe(input);
        assert_eq!(report.who, "Alacritty");
        assert_eq!(report.who_pid, 11);
        assert_ne!(report.who, "rustc");
        assert!(!report.would_fire);
    }

    #[test]
    fn stutter_lane_prefers_task_qos_not_nice() {
        let mut matcher = ReflexMatcher::new();
        let report = matcher.observe(stutter_input(None));
        assert_eq!(report.lane, "task-qos");
        assert_ne!(report.lane, "nice");
        assert_ne!(report.chosen, "nice");
        assert!(!kind_on_menu(ReflexActionKind::Nice));
    }

    #[test]
    fn isolated_questions_never_set_would_fire() {
        let who = [MatcherWhoCandidate {
            label: "Alacritty".to_string(),
            pid: 11,
            foreground: true,
            build: false,
            chromium: false,
        }];
        let mut input = stutter_input(None);
        input.who = &who;
        let mut matcher = ReflexMatcher::new();
        let report = matcher.observe(input);
        assert_eq!(report.act, "act");
        assert_eq!(report.who, "Alacritty");
        assert_eq!(report.lane, "task-qos");
        assert_eq!(report.ttl, "short");
        assert!(!report.would_fire);
        assert!(matcher
            .intent_for(
                9,
                ReflexTarget {
                    pid: 11,
                    start_sec: 1,
                    start_usec: 1,
                    name: "Alacritty".to_string(),
                },
            )
            .is_none());
    }

    #[test]
    fn next_app_scores_in_shadow_and_empty_next_fail_closes_that_question() {
        let next = [MatcherNextCandidate {
            label: "Safari".to_string(),
        }];
        let mut with_next = stutter_input(None);
        with_next.next = &next;
        let mut matcher = ReflexMatcher::new();
        let picked = matcher.observe(with_next);
        assert_eq!(picked.next, "Safari");
        assert!(!picked.would_fire);
        let empty = matcher.observe(stutter_input(None));
        assert!(empty.next.is_empty());
    }

    #[test]
    fn empty_who_fail_closes_who_without_touching_kind() {
        let mut matcher = ReflexMatcher::new();
        let report = matcher.observe(stutter_input(None));
        assert_eq!(report.chosen, "interaction-qos");
        assert!(report.who.is_empty());
        assert_eq!(report.who_pid, 0);
    }

    #[test]
    fn pressure_lane_can_prefer_nice_while_kind_stays_temporal_boost() {
        let mut matcher = ReflexMatcher::new();
        let report = matcher.observe(pressure_input(None));
        assert_eq!(report.chosen, "temporal-boost");
        assert_eq!(report.lane, "nice");
        assert!(!report.would_fire);
    }
}

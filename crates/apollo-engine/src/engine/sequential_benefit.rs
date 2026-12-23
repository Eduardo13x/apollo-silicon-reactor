//! Bounded diagnostic of randomized, receipt-backed micro-canary utility pairs.
//!
//! This is not an actuator, causal certificate, or direct UX measurement.
//! Under the protocol's randomization/carryover assumptions, Hoeffding with
//! alpha/(K*n*(n+1)) controls repeated inspection within one diagnostic run.
//! It targets the running average of conditional pair effects, not the next
//! individual action. Missing assignments invalidate claims rather than
//! disappearing from the estimator. No group/alpha slot is ever recycled.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::engine::microexperiment_actions::{family_horizon_cycles, parse_action_key};

pub const MAX_BENEFIT_GROUPS: usize = 64;
const REPLAY_WINDOW: u64 = 256;
const MAX_SAMPLES: u64 = 1_000_000;
const RUN_ALPHA: f64 = 0.05;
const MINIMUM_EFFECT: f64 = 0.02;
const UTILITY_SCALE: f64 = 1_000_000.0;

/// Private-to-the-producer input in production. Public for contract tests;
/// never deserialized or accepted through a daemon command.
#[derive(Debug, Clone)]
pub struct BenefitObservation {
    pub boot_epoch: u64,
    pub sequence: u64,
    pub action_key: String,
    pub stratum_hash: u64,
    pub policy_version: u32,
    pub horizon_cycles: u64,
    pub deadline_cycles: u64,
    pub treatment_start: u64,
    pub treatment_end: u64,
    pub control_start: u64,
    pub control_end: u64,
    pub treatment_utility_micros: i64,
    pub control_utility_micros: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct BenefitKey {
    pub action_key: String,
    pub stratum_hash: u64,
    pub policy_version: u32,
    pub horizon_cycles: u64,
    pub deadline_cycles: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum BenefitVerdict {
    Insufficient,
    Inconclusive,
    BenefitSupported,
    HarmSupported,
    ProtocolInvalid,
}

impl BenefitVerdict {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Insufficient => "insufficient",
            Self::Inconclusive => "inconclusive",
            Self::BenefitSupported => "benefit-supported",
            Self::HarmSupported => "harm-supported",
            Self::ProtocolInvalid => "protocol-invalid",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BenefitEstimate {
    pub key: BenefitKey,
    pub samples: u64,
    pub mean: f64,
    pub lower: f64,
    pub upper: f64,
    pub minimum_effect: f64,
    pub verdict: BenefitVerdict,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SequentialBenefitStatus {
    pub schema_version: u16,
    pub metric: String,
    pub boot_epoch: u64,
    pub accepted_pairs: u64,
    pub replayed_pairs: u64,
    pub rejected_pairs: u64,
    pub groups: u64,
    pub benefit_supported_groups: u64,
    pub harm_supported_groups: u64,
    pub blocker: String,
    /// Never promoted from system-utility evidence by this component.
    pub user_benefit_verified: bool,
    pub latest: Option<BenefitEstimate>,
}

#[derive(Debug, Clone, Default)]
struct RunningEffect {
    n: u64,
    sum_micros: i128,
}

impl RunningEffect {
    fn estimate(&self, key: BenefitKey, invalid: bool) -> BenefitEstimate {
        let n = self.n as f64;
        let mean = self.sum_micros as f64 / (n * UTILITY_SCALE);
        // Pair effects are in [-2,2]: range=4. Summing 1/(n(n+1))
        // over n is 1; splitting again over K protects all fixed slots.
        let radius = 4.0
            * ((2.0 * n * (n + 1.0) * MAX_BENEFIT_GROUPS as f64 / RUN_ALPHA).ln() / (2.0 * n))
                .sqrt();
        let lower = (mean - radius).max(-2.0);
        let upper = (mean + radius).min(2.0);
        let verdict = if invalid {
            BenefitVerdict::ProtocolInvalid
        } else if self.n < 30 {
            BenefitVerdict::Insufficient
        } else if lower > MINIMUM_EFFECT {
            BenefitVerdict::BenefitSupported
        } else if upper < -MINIMUM_EFFECT {
            BenefitVerdict::HarmSupported
        } else {
            BenefitVerdict::Inconclusive
        };
        BenefitEstimate {
            key,
            samples: self.n,
            mean,
            lower,
            upper,
            minimum_effect: MINIMUM_EFFECT,
            verdict,
        }
    }
}

#[derive(Debug, Clone)]
pub struct SequentialBenefitVerifier {
    epoch: u64,
    groups: BTreeMap<BenefitKey, RunningEffect>,
    seen: BTreeSet<u64>,
    replay_floor: u64,
    accepted: u64,
    replayed: u64,
    rejected: u64,
    blocker: &'static str,
    latest: Option<BenefitKey>,
}

impl Default for SequentialBenefitVerifier {
    fn default() -> Self {
        let mut verifier = Self::new(0);
        verifier.invalidate("restored-run-unverified");
        verifier
    }
}

impl SequentialBenefitVerifier {
    pub fn new(epoch: u64) -> Self {
        Self {
            epoch,
            groups: BTreeMap::new(),
            seen: BTreeSet::new(),
            replay_floor: 0,
            accepted: 0,
            replayed: 0,
            rejected: 0,
            blocker: "",
            latest: None,
        }
    }

    pub fn invalidate(&mut self, reason: &'static str) {
        if self.blocker.is_empty() {
            self.blocker = reason;
        }
    }

    pub(crate) fn blocker(&self) -> Option<&'static str> {
        (!self.blocker.is_empty()).then_some(self.blocker)
    }

    pub fn record(&mut self, observation: BenefitObservation) -> bool {
        if !self.blocker.is_empty() {
            self.rejected = self.rejected.saturating_add(1);
            return false;
        }
        if let Err(reason) = self.validate(&observation) {
            self.rejected = self.rejected.saturating_add(1);
            self.invalidate(reason);
            return false;
        }
        let sequence = observation.sequence;
        if sequence <= self.replay_floor || self.seen.contains(&sequence) {
            self.replayed = self.replayed.saturating_add(1);
            return false;
        }
        self.replay_floor = self
            .replay_floor
            .max(sequence.saturating_sub(REPLAY_WINDOW));
        while self.seen.first().is_some_and(|id| *id <= self.replay_floor) {
            self.seen.pop_first();
        }
        self.seen.insert(sequence);
        let key = BenefitKey {
            action_key: observation.action_key,
            stratum_hash: observation.stratum_hash,
            policy_version: observation.policy_version,
            horizon_cycles: observation.horizon_cycles,
            deadline_cycles: observation.deadline_cycles,
        };
        if !self.groups.contains_key(&key) && self.groups.len() >= MAX_BENEFIT_GROUPS {
            self.rejected = self.rejected.saturating_add(1);
            self.invalidate("group-capacity");
            return false;
        }
        let stats = self.groups.entry(key.clone()).or_default();
        if stats.n >= MAX_SAMPLES {
            self.rejected = self.rejected.saturating_add(1);
            self.invalidate("sample-capacity");
            return false;
        }
        stats.n += 1;
        stats.sum_micros += i128::from(observation.treatment_utility_micros)
            - i128::from(observation.control_utility_micros);
        self.accepted = self.accepted.saturating_add(1);
        self.latest = Some(key);
        true
    }

    fn validate(&self, sample: &BenefitObservation) -> Result<(), &'static str> {
        if self.epoch == 0 || sample.boot_epoch != self.epoch || sample.sequence == 0 {
            return Err("foreign-or-missing-identity");
        }
        if sample.action_key.len() > 96 || sample.stratum_hash == 0 {
            return Err("missing-context");
        }
        let action = parse_action_key(&sample.action_key).map_err(|_| "uncatalogued-action")?;
        if family_horizon_cycles(action.family).map(u64::from) != Some(sample.horizon_cycles) {
            return Err("horizon-mismatch");
        }
        if sample.treatment_end.checked_sub(sample.treatment_start) != Some(sample.horizon_cycles)
            || sample.control_end.checked_sub(sample.control_start) != Some(sample.horizon_cycles)
            || sample.horizon_cycles == 0
        {
            return Err("incomplete-or-late-window");
        }
        if sample.treatment_start < sample.control_end
            && sample.control_start < sample.treatment_end
        {
            return Err("overlapping-arms");
        }
        let span = sample.control_end.max(sample.treatment_end)
            - sample.control_start.min(sample.treatment_start);
        if span > sample.deadline_cycles {
            return Err("experiment-deadline");
        }
        if !(-1_000_000..=1_000_000).contains(&sample.treatment_utility_micros)
            || !(-1_000_000..=1_000_000).contains(&sample.control_utility_micros)
        {
            return Err("utility-out-of-range");
        }
        Ok(())
    }

    pub fn snapshot(&self) -> SequentialBenefitStatus {
        let invalid = !self.blocker.is_empty();
        let mut positive = 0;
        let mut negative = 0;
        for (key, stats) in &self.groups {
            match stats.estimate(key.clone(), invalid).verdict {
                BenefitVerdict::BenefitSupported => positive += 1,
                BenefitVerdict::HarmSupported => negative += 1,
                _ => {}
            }
        }
        SequentialBenefitStatus {
            schema_version: 1,
            metric: "paired-system-utility".into(),
            boot_epoch: self.epoch,
            accepted_pairs: self.accepted,
            replayed_pairs: self.replayed,
            rejected_pairs: self.rejected,
            groups: self.groups.len() as u64,
            benefit_supported_groups: positive,
            harm_supported_groups: negative,
            blocker: self.blocker.into(),
            user_benefit_verified: false,
            latest: self.latest.as_ref().and_then(|key| {
                self.groups
                    .get(key)
                    .map(|stats| stats.estimate(key.clone(), invalid))
            }),
        }
    }
}

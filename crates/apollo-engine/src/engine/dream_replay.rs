//! Bounded DREAM-style replay of evaluated RSI search branches.
//!
//! This optimizes investigation order, not OS counterfactuals. Recorded scores
//! are never training labels, actuator permits, Gold, or promotion authority.

use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::self_improvement_foundry::ReplayKind;
use super::telemetry_medallion::HardwareRegime;

const VERSION: u16 = 1;
const MAX_WORLDS: usize = 8;
const MAX_TRIALS: usize = 8;
const MAX_BYTES: u64 = 32 * 1024;
const ATTEMPT_COST: f64 = 0.02;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DreamScope {
    pub installation_id: u64,
    pub capability_revision: u64,
    pub hardware: HardwareRegime,
}

impl DreamScope {
    fn valid(self) -> bool {
        self.installation_id != 0
            && self.capability_revision != 0
            && self.hardware.ram_gib > 0
            && self
                .hardware
                .p_core_count
                .saturating_add(self.hardware.e_core_count)
                > 0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DreamBranch {
    Foundry,
    Core,
    Meta,
    Jepa,
}

impl DreamBranch {
    pub fn index(self) -> usize {
        match self {
            Self::Foundry => 0,
            Self::Core => 1,
            Self::Meta => 2,
            Self::Jepa => 3,
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DreamPolicy {
    #[default]
    Incumbent,
    PredictionFirst,
    StabilityFirst,
}

impl DreamPolicy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Incumbent => "baseline",
            Self::PredictionFirst => "prediction",
            Self::StabilityFirst => "stability",
        }
    }

    fn order(self) -> [DreamBranch; 4] {
        use DreamBranch::*;
        match self {
            Self::Incumbent => [Foundry, Core, Meta, Jepa],
            Self::PredictionFirst => [Jepa, Foundry, Core, Meta],
            Self::StabilityFirst => [Core, Meta, Foundry, Jepa],
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RecordedTrial {
    candidate_id: u64,
    branch: DreamBranch,
    score: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct DiscoveryWorld {
    parent_generation: u64,
    regime: ReplayKind,
    trials: Vec<RecordedTrial>,
}

impl DiscoveryWorld {
    fn replay(&self, policy: DreamPolicy, eligible: [bool; 4]) -> Option<f64> {
        // The policy sees branch identities, never unrevealed rewards. Missing
        // branches have no fabricated continuation. One fork per branch, budget 2.
        let mut revealed = 0;
        let mut best = f64::NEG_INFINITY;
        let mut discovery_yield = 0.0;
        for branch in policy.order() {
            if !eligible[branch.index()] {
                continue;
            }
            if let Some(trial) = self.trials.iter().find(|trial| trial.branch == branch) {
                best = best.max(trial.score);
                discovery_yield += best;
                revealed += 1;
                if revealed == 2 {
                    return Some(discovery_yield / 2.0 - ATTEMPT_COST * 2.0);
                }
            }
        }
        None
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DreamReplayStatus {
    pub worlds: usize,
    pub trials: usize,
    pub evaluations: u64,
    pub influenced: u64,
    pub policy: DreamPolicy,
    pub blocker: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DreamReplay {
    version: u16,
    scope: Option<DreamScope>,
    worlds: Vec<DiscoveryWorld>,
    admissions: u64,
    last_served: [u64; 4],
    #[serde(skip)]
    policy: DreamPolicy,
    #[serde(skip)]
    evaluated_regime: Option<ReplayKind>,
    #[serde(skip)]
    evaluated_eligible: [bool; 4],
    #[serde(skip)]
    evaluations: u64,
    #[serde(skip)]
    influenced: u64,
    #[serde(skip)]
    allowed: bool,
    #[serde(skip)]
    comparable_worlds: usize,
}

impl Default for DreamReplay {
    fn default() -> Self {
        Self {
            version: VERSION,
            scope: None,
            worlds: Vec::new(),
            admissions: 0,
            last_served: [0; 4],
            policy: DreamPolicy::Incumbent,
            evaluated_regime: None,
            evaluated_eligible: [false; 4],
            evaluations: 0,
            influenced: 0,
            allowed: false,
            comparable_worlds: 0,
        }
    }
}

impl DreamReplay {
    pub fn set_context(&mut self, scope: DreamScope, allowed: bool) {
        let scope = scope.valid().then_some(scope);
        if self.scope != scope {
            *self = Self::default();
            self.scope = scope;
        }
        self.allowed = allowed && scope.is_some();
    }

    pub fn scope(&self) -> Option<DreamScope> {
        self.scope
    }

    pub fn record(
        &mut self,
        scope: DreamScope,
        parent_generation: u64,
        regime: ReplayKind,
        candidate_id: u64,
        branch: DreamBranch,
        score: f64,
    ) -> bool {
        if self.scope != Some(scope)
            || !scope.valid()
            || candidate_id == 0
            || !score.is_finite()
            || !(-1.0..=1.0).contains(&score)
            || self.worlds.iter().any(|world| {
                world
                    .trials
                    .iter()
                    .any(|trial| trial.candidate_id == candidate_id)
            })
        {
            return false;
        }
        let append = self.worlds.last().is_some_and(|world| {
            world.parent_generation == parent_generation
                && world.regime == regime
                && world.trials.len() < MAX_TRIALS
        });
        if !append {
            if self.worlds.len() == MAX_WORLDS {
                self.worlds.remove(0);
            }
            self.worlds.push(DiscoveryWorld {
                parent_generation,
                regime,
                trials: Vec::new(),
            });
        }
        self.worlds
            .last_mut()
            .expect("world created")
            .trials
            .push(RecordedTrial {
                candidate_id,
                branch,
                score,
            });
        self.evaluated_regime = None;
        self.policy = DreamPolicy::Incumbent;
        true
    }

    pub fn invalidate_candidate(&mut self, candidate_id: u64) {
        for world in &mut self.worlds {
            for trial in &mut world.trials {
                if trial.candidate_id == candidate_id {
                    trial.score = -1.0;
                }
            }
        }
        self.policy = DreamPolicy::Incumbent;
        self.evaluated_regime = None;
    }

    fn evaluate(&mut self, regime: ReplayKind, eligible: [bool; 4]) {
        if self.evaluated_regime == Some(regime) && self.evaluated_eligible == eligible {
            return;
        }
        self.evaluated_regime = Some(regime);
        self.evaluated_eligible = eligible;
        self.policy = DreamPolicy::Incumbent;
        let worlds: Vec<_> = self
            .worlds
            .iter()
            .filter(|world| {
                world.regime == regime
                    && eligible.iter().enumerate().all(|(i, present)| {
                        !present || world.trials.iter().any(|trial| trial.branch.index() == i)
                    })
                    && world.replay(DreamPolicy::Incumbent, eligible).is_some()
            })
            .collect();
        self.comparable_worlds = worlds.len();
        if worlds.len() < 3 {
            self.policy = DreamPolicy::Incumbent;
            return;
        }
        // Select on earlier roots, validate once on the most recent root. The
        // fixed catalog cannot fit arbitrary code to held-out reward values.
        let split = worlds.len() - 1;
        let incumbent = self.policy;
        let score = |policy: DreamPolicy, end: usize| -> f64 {
            worlds[..end]
                .iter()
                .map(|w| w.replay(policy, eligible).unwrap_or(-1.0))
                .sum::<f64>()
                / end as f64
        };
        let mut winner = incumbent;
        let mut best = score(incumbent, split);
        for policy in [
            DreamPolicy::Incumbent,
            DreamPolicy::PredictionFirst,
            DreamPolicy::StabilityFirst,
        ] {
            self.evaluations = self.evaluations.saturating_add(worlds.len() as u64);
            let value = score(policy, split);
            if value > best + 0.01
                && worlds.iter().all(|world| {
                    world.replay(policy, eligible).unwrap_or(-1.0) + 1e-12
                        >= world.replay(incumbent, eligible).unwrap_or(-1.0)
                })
            {
                best = value;
                winner = policy;
            }
        }
        self.policy = winner;
    }

    /// Select only among proposals the normal generators already admitted.
    pub fn choose(&mut self, eligible: [bool; 4], regime: ReplayKind) -> Option<DreamBranch> {
        if !self.allowed || !eligible.iter().any(|value| *value) {
            return None;
        }
        self.evaluate(regime, eligible);
        self.admissions = self.admissions.saturating_add(1);
        let baseline = DreamPolicy::Incumbent
            .order()
            .into_iter()
            .find(|b| eligible[b.index()]);
        let selected = if self.admissions % 4 == 0 {
            DreamPolicy::Incumbent
                .order()
                .into_iter()
                .filter(|b| eligible[b.index()])
                .min_by_key(|b| self.last_served[b.index()])
        } else {
            self.policy
                .order()
                .into_iter()
                .find(|b| eligible[b.index()])
        };
        if let Some(branch) = selected {
            self.last_served[branch.index()] = self.admissions;
            if selected != baseline {
                self.influenced = self.influenced.saturating_add(1);
            }
        }
        selected
    }

    pub fn status(&self) -> DreamReplayStatus {
        DreamReplayStatus {
            worlds: self.worlds.len(),
            trials: self.worlds.iter().map(|world| world.trials.len()).sum(),
            evaluations: self.evaluations,
            influenced: self.influenced,
            policy: self.policy,
            blocker: if self.scope.is_none() {
                "origin"
            } else if !self.allowed {
                "parked"
            } else if self.comparable_worlds < 3 {
                "coverage"
            } else {
                ""
            }
            .to_string(),
        }
    }

    pub fn persist_atomic(&self, path: &Path) -> io::Result<()> {
        let bytes = serde_json::to_vec(self).map_err(io::Error::other)?;
        if bytes.len() as u64 > MAX_BYTES {
            return Err(io::Error::other("dream checkpoint exceeds bound"));
        }
        let temporary = path.with_extension("tmp");
        let mut options = OpenOptions::new();
        options.write(true).truncate(true).create(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temporary)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
        file.write_all(&bytes)?;
        file.sync_all()?;
        fs::rename(temporary, path)
    }

    pub fn load(path: &Path) -> io::Result<Self> {
        if fs::metadata(path)?.len() > MAX_BYTES {
            return Err(io::Error::other("dream checkpoint exceeds bound"));
        }
        let mut bytes = Vec::new();
        fs::File::open(path)?
            .take(MAX_BYTES + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_BYTES {
            return Err(io::Error::other("dream checkpoint exceeds bound"));
        }
        let replay: Self = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
        let mut ids = std::collections::HashSet::new();
        if replay.version != VERSION
            || replay.worlds.len() > MAX_WORLDS
            || replay.scope.is_some_and(|scope| !scope.valid())
            || replay.worlds.iter().any(|world| {
                world.trials.is_empty()
                    || world.trials.len() > MAX_TRIALS
                    || world.trials.iter().any(|trial| {
                        trial.candidate_id == 0
                            || !ids.insert(trial.candidate_id)
                            || !trial.score.is_finite()
                            || !(-1.0..=1.0).contains(&trial.score)
                    })
            })
            || replay
                .last_served
                .iter()
                .any(|served| *served > replay.admissions)
        {
            return Err(io::Error::other("invalid dream checkpoint"));
        }
        Ok(replay)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scope() -> DreamScope {
        DreamScope {
            installation_id: 7,
            capability_revision: 1,
            hardware: HardwareRegime {
                ram_gib: 16,
                p_core_count: 4,
                e_core_count: 6,
            },
        }
    }

    fn replay_with_worlds(jepa_scores: &[f64]) -> DreamReplay {
        let mut replay = DreamReplay::default();
        replay.set_context(scope(), true);
        for (root, &jepa) in jepa_scores.iter().enumerate() {
            for (offset, (branch, score)) in [
                (DreamBranch::Foundry, 0.1),
                (DreamBranch::Core, 0.05),
                (DreamBranch::Meta, 0.0),
                (DreamBranch::Jepa, jepa),
            ]
            .into_iter()
            .enumerate()
            {
                assert!(replay.record(
                    scope(),
                    root as u64,
                    ReplayKind::Normal,
                    1 + (root * 4 + offset) as u64,
                    branch,
                    score
                ));
            }
        }
        replay
    }

    #[test]
    fn dream_selects_recorded_yield_without_repeating_evaluations() {
        let mut replay = replay_with_worlds(&[0.8, 0.8, 0.8]);
        assert_eq!(
            replay.choose([true; 4], ReplayKind::Normal),
            Some(DreamBranch::Jepa)
        );
        let status = replay.status();
        assert_eq!(status.policy, DreamPolicy::PredictionFirst);
        assert_eq!(status.trials, 12);
        assert_eq!(status.evaluations, 9);
        assert_eq!(status.influenced, 1);
        replay.choose([true; 4], ReplayKind::Normal);
        assert_eq!(replay.status().evaluations, status.evaluations);
    }

    #[test]
    fn dream_holdout_regression_preserves_incumbent() {
        let mut replay = replay_with_worlds(&[0.8, 0.8, -1.0]);
        assert_eq!(
            replay.choose([true; 4], ReplayKind::Normal),
            Some(DreamBranch::Foundry)
        );
        assert_eq!(replay.status().policy, DreamPolicy::Incumbent);
    }

    #[test]
    fn dream_ties_and_absent_branch_coverage_are_not_improvements() {
        let mut replay = replay_with_worlds(&[0.1, 0.1, 0.1]);
        replay.choose([true; 4], ReplayKind::Normal);
        assert_eq!(replay.status().policy, DreamPolicy::Incumbent);
        for world in &mut replay.worlds {
            world.trials.retain(|t| t.branch != DreamBranch::Jepa);
        }
        replay.evaluated_regime = None;
        replay.choose([true; 4], ReplayKind::Normal);
        assert_eq!(replay.status().blocker, "coverage");
    }

    #[test]
    fn dream_fairness_never_invents_proposals() {
        let mut replay = DreamReplay::default();
        replay.set_context(scope(), true);
        let mut choices = Vec::new();
        for _ in 0..8 {
            choices.push(replay.choose([true, false, false, true], ReplayKind::Normal));
        }
        assert!(choices.contains(&Some(DreamBranch::Jepa)));
        assert!(!choices.contains(&Some(DreamBranch::Core)));
        assert_eq!(replay.choose([false; 4], ReplayKind::Normal), None);
        assert_eq!(replay.status().trials, 0);
    }

    #[test]
    fn dream_parked_or_unknown_origin_does_no_work() {
        let mut replay = replay_with_worlds(&[0.8, 0.8, 0.8]);
        replay.set_context(scope(), false);
        assert_eq!(replay.choose([true; 4], ReplayKind::Normal), None);
        assert_eq!(replay.status().evaluations, 0);
        assert_eq!(replay.status().blocker, "parked");
        replay.set_context(
            DreamScope {
                installation_id: 0,
                ..scope()
            },
            true,
        );
        assert_eq!(replay.choose([true; 4], ReplayKind::Normal), None);
        assert_eq!(replay.status().blocker, "origin");
        assert_eq!(replay.status().trials, 0);
    }

    #[test]
    fn dream_scope_change_and_rollback_invalidate_advice() {
        let mut replay = replay_with_worlds(&[0.8, 0.8, 0.8]);
        replay.choose([true; 4], ReplayKind::Normal);
        replay.invalidate_candidate(12);
        assert_eq!(replay.status().policy, DreamPolicy::Incumbent);
        replay.choose([true; 4], ReplayKind::Normal);
        assert_eq!(replay.status().policy, DreamPolicy::Incumbent);
        for ram in [8, 16, 32] {
            let mut changed = scope();
            changed.hardware.ram_gib = ram;
            changed.capability_revision += ram as u64;
            replay.set_context(changed, true);
            assert_eq!(replay.status().trials, 0);
        }
    }

    #[test]
    fn dream_rejects_duplicate_nonfinite_and_out_of_scope_rewards() {
        let mut replay = replay_with_worlds(&[0.8]);
        for score in [f64::NAN, f64::INFINITY, -1.1, 1.1] {
            assert!(!replay.record(
                scope(),
                2,
                ReplayKind::Normal,
                100,
                DreamBranch::Jepa,
                score
            ));
        }
        assert!(!replay.record(scope(), 2, ReplayKind::Normal, 1, DreamBranch::Jepa, 0.5));
        assert!(!replay.record(
            DreamScope {
                installation_id: 8,
                ..scope()
            },
            2,
            ReplayKind::Normal,
            100,
            DreamBranch::Jepa,
            0.5
        ));
        assert_eq!(replay.status().trials, 4);
    }

    #[test]
    fn dream_bounds_trace_and_restore_does_not_trust_a_winner() {
        let mut replay = replay_with_worlds(&[0.8, 0.8, 0.8]);
        for id in 13..200 {
            replay.record(
                scope(),
                id / 8,
                ReplayKind::Normal,
                id,
                DreamBranch::Foundry,
                0.1,
            );
        }
        assert!(replay.status().worlds <= 8);
        assert!(replay.status().trials <= 64);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dream.json");
        replay.persist_atomic(&path).unwrap();
        let mut restored = DreamReplay::load(&path).unwrap();
        assert_eq!(restored.status().trials, replay.status().trials);
        assert_eq!(restored.status().policy, DreamPolicy::Incumbent);
        assert_eq!(restored.choose([true; 4], ReplayKind::Normal), None);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        let mut corrupt: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        corrupt["version"] = serde_json::json!(99);
        fs::write(&path, serde_json::to_vec(&corrupt).unwrap()).unwrap();
        assert!(DreamReplay::load(&path).is_err());
        fs::write(&path, vec![b' '; MAX_BYTES as usize + 1]).unwrap();
        assert!(DreamReplay::load(&path).is_err());
    }

    #[test]
    fn dream_regime_and_live_proposal_set_must_match_replay() {
        let mut replay = replay_with_worlds(&[0.8, 0.8, 0.8]);
        replay.choose([true; 4], ReplayKind::Thermal);
        assert_eq!(replay.status().blocker, "coverage");
        assert_eq!(replay.status().evaluations, 0);
        replay.choose([true, true, true, false], ReplayKind::Normal);
        assert_eq!(replay.status().policy, DreamPolicy::Incumbent);
    }
}

//! Shadow-only, bounded self-improvement proposals.
//!
//! This module intentionally cannot reach an actuator, policy store, learned
//! state, evidence promotion, or AIS. It turns normalized observations into a
//! small advisory backlog and evaluates supplied replay episodes.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::Path;

use serde::{Deserialize, Serialize};

const MAX_CANDIDATES: usize = 32;
const MAX_STALENESS: u8 = 2;
const MIN_OPTIONAL_COST_MS: f64 = 4.0;
const NEGATIVE_VALUE: f64 = -0.01;
const FOUNDRY_SCHEMA_VERSION: u16 = 1;
const MAX_PERSISTED_BYTES: u64 = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FoundryAuthority {
    Shadow,
}

impl Default for FoundryAuthority {
    fn default() -> Self {
        Self::Shadow
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ImprovementFamily {
    OptionalCadence,
    ComputeRouting,
    ExplorationRate,
    ReasoningBudget,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct FoundryObservation {
    pub cycle: u64,
    pub capability_revision: u64,
    pub continuity_allows_optional_work: bool,
    pub optional_cost_ms: f64,
    pub realized_value: f64,
    pub staleness: u8,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ImprovementCandidate {
    pub id: u64,
    pub family: ImprovementFamily,
    /// A normalized advisory delta, not an executable setting.
    pub proposed_delta: f64,
    pub created_cycle: u64,
    pub capability_revision: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ReplayEpisode {
    pub cycle: u64,
    pub safe: bool,
    pub user_latency_ms: f64,
    pub optional_cost_ms: f64,
    pub realized_value: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ReplayVerdict {
    InsufficientEvidence,
    Rejected,
    AdvisoryValidated,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct FoundryStatus {
    pub authority: FoundryAuthority,
    pub candidates: usize,
    pub latest_family: Option<ImprovementFamily>,
    pub rejected_observations: u64,
    pub blocked_observations: u64,
    pub applied: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PersistedFoundry {
    schema_version: u16,
    candidates: Vec<ImprovementCandidate>,
    rejected_observations: u64,
    blocked_observations: u64,
}

impl Default for FoundryStatus {
    fn default() -> Self {
        Self {
            authority: FoundryAuthority::Shadow,
            candidates: 0,
            latest_family: None,
            rejected_observations: 0,
            blocked_observations: 0,
            applied: false,
        }
    }
}

#[derive(Debug, Default)]
pub struct SelfImprovementFoundry {
    candidates: Vec<ImprovementCandidate>,
    rejected_observations: u64,
    blocked_observations: u64,
}

impl SelfImprovementFoundry {
    /// Unsafe or stale inputs are refused; blocked continuity is never relaxed.
    pub fn observe(&mut self, observation: FoundryObservation) -> FoundryStatus {
        if !observation.optional_cost_ms.is_finite() || !observation.realized_value.is_finite() {
            self.rejected_observations = self.rejected_observations.saturating_add(1);
            return self.status();
        }
        if !observation.continuity_allows_optional_work || observation.staleness > MAX_STALENESS {
            self.blocked_observations = self.blocked_observations.saturating_add(1);
            return self.status();
        }
        if observation.optional_cost_ms < MIN_OPTIONAL_COST_MS
            || observation.realized_value > NEGATIVE_VALUE
        {
            return self.status();
        }
        let candidate = ImprovementCandidate {
            id: candidate_id(observation),
            family: ImprovementFamily::OptionalCadence,
            proposed_delta: -0.10,
            created_cycle: observation.cycle,
            capability_revision: observation.capability_revision,
        };
        if !self
            .candidates
            .iter()
            .any(|existing| existing.id == candidate.id)
        {
            if self.candidates.len() == MAX_CANDIDATES {
                self.candidates.remove(0);
            }
            self.candidates.push(candidate);
        }
        self.status()
    }

    /// Pure replay comparison: safety first, then latency and optional cost.
    pub fn evaluate_replay(
        &self,
        candidate: &ImprovementCandidate,
        episodes: &[ReplayEpisode],
    ) -> ReplayVerdict {
        if !self.candidates.iter().any(|known| known.id == candidate.id) || episodes.len() < 4 {
            return ReplayVerdict::InsufficientEvidence;
        }
        let mut baseline = 0.0;
        let mut proposal = 0.0;
        for episode in episodes {
            if !episode.safe
                || !episode.user_latency_ms.is_finite()
                || !episode.optional_cost_ms.is_finite()
                || !episode.realized_value.is_finite()
            {
                return ReplayVerdict::Rejected;
            }
            baseline += episode.realized_value - episode.user_latency_ms * 0.001;
            proposal += episode.realized_value
                - episode.optional_cost_ms * (1.0 + candidate.proposed_delta) * 0.01
                - episode.user_latency_ms * 0.001;
        }
        if proposal > baseline + 0.001 {
            ReplayVerdict::AdvisoryValidated
        } else {
            ReplayVerdict::Rejected
        }
    }

    pub fn candidates(&self) -> &[ImprovementCandidate] {
        &self.candidates
    }

    /// Checkpoints only compact advisory metadata. The write is atomic and
    /// private; a corrupt or incompatible checkpoint is refused, not guessed.
    pub fn persist_atomic(&self, path: &Path) -> io::Result<()> {
        let persisted = PersistedFoundry {
            schema_version: FOUNDRY_SCHEMA_VERSION,
            candidates: self.candidates.clone(),
            rejected_observations: self.rejected_observations,
            blocked_observations: self.blocked_observations,
        };
        let bytes = serde_json::to_vec(&persisted)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        if bytes.len() as u64 > MAX_PERSISTED_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "foundry checkpoint exceeds bound",
            ));
        }
        let parent = path.parent().unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent)?;
        let temporary = path.with_extension("tmp");
        let mut file = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(&temporary)?;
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
        let metadata = fs::metadata(path)?;
        if !metadata.is_file() || metadata.len() > MAX_PERSISTED_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid foundry checkpoint",
            ));
        }
        let persisted: PersistedFoundry = serde_json::from_slice(&fs::read(path)?)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        if persisted.schema_version != FOUNDRY_SCHEMA_VERSION
            || persisted.candidates.len() > MAX_CANDIDATES
            || persisted.candidates.iter().any(|candidate| {
                !candidate.proposed_delta.is_finite()
                    || candidate.proposed_delta < -1.0
                    || candidate.proposed_delta > 1.0
            })
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unsupported or malformed foundry checkpoint",
            ));
        }
        Ok(Self {
            candidates: persisted.candidates,
            rejected_observations: persisted.rejected_observations,
            blocked_observations: persisted.blocked_observations,
        })
    }

    pub fn status(&self) -> FoundryStatus {
        FoundryStatus {
            authority: FoundryAuthority::Shadow,
            candidates: self.candidates.len(),
            latest_family: self.candidates.last().map(|candidate| candidate.family),
            rejected_observations: self.rejected_observations,
            blocked_observations: self.blocked_observations,
            applied: false,
        }
    }
}

fn candidate_id(observation: FoundryObservation) -> u64 {
    observation.cycle.rotate_left(17)
        ^ observation.capability_revision.rotate_left(3)
        ^ observation.optional_cost_ms.to_bits()
        ^ observation.realized_value.to_bits().rotate_left(29)
}

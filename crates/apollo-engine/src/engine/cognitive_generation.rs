//! Atomic complete-generation persistence for the unified cognitive model.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::engine::machine_understanding::{
    DescriptorId, EntityId, ExpansionManifest, ExpansionStage, ObservationAdmissionProposal,
    SourceId, UnderstandingIdentity, WorkloadClass,
};
use crate::engine::rsi::GenerationId;
use crate::engine::unified_cognitive_heads::{
    AbsorptionState, HeadParityEvidence, UNIFIED_HEAD_COUNT,
};
use crate::engine::unified_cognitive_learning::UnifiedLearningState;

pub const HEAD_COUNT: usize = UNIFIED_HEAD_COUNT;
pub const ACTION_HEAD_INDEX: usize = HEAD_COUNT - 1;
pub const FEATURE_SCHEMA_VERSION: u16 = 1;
const MAX_BUNDLE_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CognitiveGeneration {
    pub id: GenerationId,
    pub parent: Option<GenerationId>,
    pub feature_schema: u16,
    pub head_generations: [GenerationId; HEAD_COUNT],
    /// Complete shared learned state, committed with every head as one unit.
    pub learning: UnifiedLearningState,
    /// Bounded per-head calibration, never a cross-generation partial overlay.
    pub head_authority: [f32; HEAD_COUNT],
    /// Promoted capability state. Mutable parity observations live in the
    /// runtime checkpoint and are frozen into a new generation only at the
    /// same atomic generation boundary as all other cognitive state.
    #[serde(default = "default_absorption_states")]
    pub head_absorption: [AbsorptionState; HEAD_COUNT],
    #[serde(default)]
    pub head_parity: [HeadParityEvidence; HEAD_COUNT],
}

impl CognitiveGeneration {
    pub fn new(id: GenerationId, parent: Option<GenerationId>, feature_schema: u16) -> Self {
        Self {
            id,
            parent,
            feature_schema,
            head_generations: [id; HEAD_COUNT],
            learning: UnifiedLearningState::default(),
            head_authority: [0.5; HEAD_COUNT],
            head_absorption: default_absorption_states(),
            head_parity: [HeadParityEvidence::default(); HEAD_COUNT],
        }
    }

    pub fn with_learning(mut self, learning: UnifiedLearningState) -> Self {
        self.learning = learning;
        self
    }

    pub fn action_head_authority(&self) -> f32 {
        self.head_authority[ACTION_HEAD_INDEX]
    }

    pub fn with_absorption(
        mut self,
        states: [AbsorptionState; HEAD_COUNT],
        parity: [HeadParityEvidence; HEAD_COUNT],
    ) -> Self {
        self.head_absorption = states;
        self.head_parity = parity;
        self
    }

    pub fn validate(&self) -> Result<(), GenerationError> {
        if self.feature_schema != FEATURE_SCHEMA_VERSION {
            return Err(GenerationError::InvalidBundle);
        }
        if self.id.0 == 0 {
            if self.parent.is_some() {
                return Err(GenerationError::InvalidBundle);
            }
        } else if self.parent.is_none_or(|parent| parent.0 >= self.id.0) {
            return Err(GenerationError::InvalidBundle);
        }
        if self.head_generations.iter().any(|head| *head != self.id) {
            return Err(GenerationError::MixedGeneration);
        }
        self.learning
            .validate()
            .map_err(|_| GenerationError::InvalidBundle)?;
        if self
            .head_authority
            .iter()
            .any(|value| !value.is_finite() || !(0.0..=1.0).contains(value))
        {
            return Err(GenerationError::InvalidBundle);
        }
        if self
            .head_parity
            .iter()
            .any(|evidence| evidence.validate().is_err())
        {
            return Err(GenerationError::InvalidBundle);
        }
        Ok(())
    }
}

fn default_absorption_states() -> [AbsorptionState; HEAD_COUNT] {
    [AbsorptionState::Shadow; HEAD_COUNT]
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Manifest {
    active: GenerationId,
    file: String,
    digest: u64,
    #[serde(default)]
    committed: Vec<CommittedGeneration>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct CommittedGeneration {
    id: GenerationId,
    digest: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GenerationError {
    MixedGeneration,
    InvalidBundle,
    CorruptManifest,
    Io,
}

/// Single-use, process-local approval for *observational inference only*.
/// Constructed exclusively after the existing GenerationStore authenticates
/// its committed owner. Never serialized, never grants mutation, Gold, AIS or
/// RootAction authority. Caller still must match the live producer/series.
#[derive(Debug)]
pub struct UnderstandingAdmissionReceipt {
    pub(crate) owner_generation: GenerationId,
    pub(crate) identity: UnderstandingIdentity,
    pub(crate) entity: EntityId,
    pub(crate) descriptor: DescriptorId,
    pub(crate) source: SourceId,
    pub(crate) source_generation: u64,
    pub(crate) candidate_id: u64,
    pub(crate) manifest: ExpansionManifest,
    pub(crate) observed_contexts: Vec<WorkloadClass>,
    pub(crate) issued_ns: u64,
    pub(crate) expires_ns: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnderstandingAdmissionError {
    OwnerMismatch,
    UncommittedGeneration,
    StaleOrUnsafe,
    InsufficientEvidence,
    InvalidManifest,
}

pub struct GenerationStore {
    root: PathBuf,
    active: GenerationId,
    active_digest: Option<u64>,
    committed: HashMap<GenerationId, u64>,
}

impl GenerationStore {
    pub fn open(root: impl AsRef<Path>) -> Result<Self, GenerationError> {
        let root = root.as_ref().to_path_buf();
        fs::create_dir_all(&root).map_err(|_| GenerationError::Io)?;
        let manifest_path = root.join("active.json");
        let (active, active_digest, committed) = if manifest_path.exists() {
            let (manifest, generation) = read_active_bundle(&root)?;
            let mut committed = HashMap::new();
            for entry in manifest.committed {
                if committed.insert(entry.id, entry.digest).is_some() {
                    return Err(GenerationError::CorruptManifest);
                }
            }
            (generation.id, Some(manifest.digest), committed)
        } else {
            (GenerationId(0), None, HashMap::new())
        };
        Ok(Self {
            root,
            active,
            active_digest,
            committed,
        })
    }

    pub fn active_generation(&self) -> GenerationId {
        self.active
    }

    /// Read-only discovery for the daemon's bounded background admission
    /// verifier. Never exposes or changes the committed generation authority.
    pub fn admission_root(&self) -> &Path {
        &self.root
    }

    /// Explicit admission gate owned by the same committed generation store
    /// that owns RSI/CognitiveRuntime. The RSI causal MutationAuthority must
    /// not be used for observational accuracy: no new cognitive generation
    /// is minted and no causality is inferred from a predictor score.
    pub fn issue_observational_admission(
        &self,
        rsi_generation: GenerationId,
        cognitive_generation: GenerationId,
        proposal: &ObservationAdmissionProposal,
        now_ns: u64,
    ) -> Result<UnderstandingAdmissionReceipt, UnderstandingAdmissionError> {
        self.verify_observational_owner(rsi_generation, cognitive_generation)?;
        self.issue_verified_observational_receipt(proposal, now_ns)
    }

    /// Authenticate the complete committed owner once, then verify each
    /// independent candidate in memory. Only for a utility worker; the
    /// hot daemon loop must not deserialize the same 16 MiB bundle 8 times.
    pub fn issue_observational_batch(
        &self,
        rsi_generation: GenerationId,
        cognitive_generation: GenerationId,
        proposals: &[ObservationAdmissionProposal],
        now_ns: u64,
    ) -> Vec<UnderstandingAdmissionReceipt> {
        if proposals.is_empty()
            || self
                .verify_observational_owner(rsi_generation, cognitive_generation)
                .is_err()
        {
            return Vec::new();
        }
        proposals
            .iter()
            .filter_map(|proposal| {
                self.issue_verified_observational_receipt(proposal, now_ns)
                    .ok()
            })
            .collect()
    }

    fn verify_observational_owner(
        &self,
        rsi_generation: GenerationId,
        cognitive_generation: GenerationId,
    ) -> Result<(), UnderstandingAdmissionError> {
        if self.active != rsi_generation || self.active != cognitive_generation {
            return Err(UnderstandingAdmissionError::OwnerMismatch);
        }
        if !self.is_committed(self.active) || self.load_committed_generation(self.active).is_err() {
            return Err(UnderstandingAdmissionError::UncommittedGeneration);
        }
        Ok(())
    }

    fn issue_verified_observational_receipt(
        &self,
        proposal: &ObservationAdmissionProposal,
        now_ns: u64,
    ) -> Result<UnderstandingAdmissionReceipt, UnderstandingAdmissionError> {
        let candidate = &proposal.candidate;
        if !proposal
            .witness
            .as_ref()
            .is_some_and(|permit| permit.authenticates_proposal(proposal))
        {
            return Err(UnderstandingAdmissionError::StaleOrUnsafe);
        }
        if now_ns == 0
            || proposal.identity.world.daemon_epoch == 0
            || proposal.identity.world.sleeping
            || proposal.identity.world.kill_switch
            || proposal.last_observed_ns > now_ns
            || now_ns.saturating_sub(proposal.last_observed_ns) > 5_000_000_000
            || candidate.last_updated_ns > now_ns
            || candidate.parent_generation != proposal.identity.understanding_generation
            || candidate.source_generation != proposal.source_generation
            || candidate.manifest.source != proposal.source
            || proposal.score.entity != proposal.entity
            || proposal.score.descriptor != candidate.descriptor
        {
            return Err(UnderstandingAdmissionError::StaleOrUnsafe);
        }
        let score = proposal.score;
        let best_baseline = score.best_simple_baseline_mae;
        let holdout_quality = score
            .holdout_model_mae
            .zip(score.holdout_best_baseline_mae)
            .is_some_and(|(model, baseline)| {
                model.is_finite()
                    && baseline.is_finite()
                    && baseline > 0.0
                    && model <= baseline * 0.90
            })
            && score
                .holdout_interval_coverage
                .is_some_and(|coverage| coverage >= 0.80);
        let canary_quality = score
            .canary_model_mae
            .zip(score.canary_best_baseline_mae)
            .is_some_and(|(model, baseline)| {
                model.is_finite()
                    && baseline.is_finite()
                    && baseline > 0.0
                    && model <= baseline * 0.90
            })
            && score
                .canary_interval_coverage
                .is_some_and(|coverage| coverage >= 0.80);
        if candidate.stage != ExpansionStage::Canary
            || !candidate.ready_for_authority
            || candidate.admitted_rsi_generation.is_some()
            || candidate.holdout_outcomes < 500
            || candidate.canary_outcomes < 500
            || score.independent_holdout < 500
            || !holdout_quality
            || !canary_quality
            || score
                .interval_coverage
                .is_none_or(|coverage| coverage < 0.80)
            || !candidate
                .mean_improvement
                .is_some_and(|gain| gain.is_finite() && gain > 0.0)
            || !candidate
                .confidence_lower
                .is_some_and(|lower| lower.is_finite() && lower > 0.0)
            || !score
                .model_mae
                .zip(best_baseline)
                .is_some_and(|(model, baseline)| {
                    model.is_finite()
                        && baseline.is_finite()
                        && baseline > 0.0
                        && model <= baseline * 0.90
                })
            || candidate.cost_overrun_streak != 0
            || candidate.execution_failures != 0
            || candidate.last_evaluation_us > u64::from(candidate.manifest.budget_us)
            || proposal.observed_contexts.is_empty()
            || proposal.observed_contexts.len() > 6
        {
            return Err(UnderstandingAdmissionError::InsufficientEvidence);
        }
        if candidate.manifest.inputs != vec![candidate.descriptor]
            || candidate.manifest.validate(|descriptor| {
                (descriptor == candidate.descriptor).then_some(proposal.unit)
            }) != Ok(proposal.unit)
        {
            return Err(UnderstandingAdmissionError::InvalidManifest);
        }
        Ok(UnderstandingAdmissionReceipt {
            owner_generation: self.active,
            identity: proposal.identity,
            entity: proposal.entity,
            descriptor: candidate.descriptor,
            source: proposal.source,
            source_generation: proposal.source_generation,
            candidate_id: candidate.id,
            manifest: candidate.manifest.clone(),
            observed_contexts: proposal.observed_contexts.clone(),
            issued_ns: now_ns,
            expires_ns: now_ns.saturating_add(1_000_000_000),
        })
    }

    pub fn load_active(&self) -> Result<Option<CognitiveGeneration>, GenerationError> {
        if self.active.0 == 0 && !self.root.join("active.json").exists() {
            return Ok(None);
        }
        let (_, generation) = read_active_bundle(&self.root)?;
        if generation.id != self.active {
            return Err(GenerationError::CorruptManifest);
        }
        Ok(Some(generation))
    }

    pub fn stage(&self, generation: CognitiveGeneration) -> Result<(), GenerationError> {
        generation.validate()?;
        let data = serde_json::to_vec(&generation).map_err(|_| GenerationError::InvalidBundle)?;
        if data.len() > MAX_BUNDLE_BYTES {
            return Err(GenerationError::InvalidBundle);
        }
        let path = self
            .root
            .join(format!("generation-{}.json", generation.id.0));
        if path.exists() {
            let existing = read_bounded(&path).map_err(|_| GenerationError::Io)?;
            return if existing == data {
                Ok(())
            } else {
                Err(GenerationError::InvalidBundle)
            };
        }
        atomic_write(&path, &data)
    }

    pub fn activate(&mut self, generation: CognitiveGeneration) -> Result<(), GenerationError> {
        generation.validate()?;
        self.stage(generation.clone())?;
        self.activate_staged(generation.id)?;
        self.finalize_commit(generation.id)
    }

    pub fn load_generation(
        &self,
        id: GenerationId,
    ) -> Result<CognitiveGeneration, GenerationError> {
        let path = self.root.join(format!("generation-{}.json", id.0));
        let data = read_bounded(&path).map_err(|_| GenerationError::Io)?;
        if let Some(expected) = self.committed.get(&id) {
            if digest(&data) != *expected {
                return Err(GenerationError::CorruptManifest);
            }
        }
        let generation: CognitiveGeneration =
            serde_json::from_slice(&data).map_err(|_| GenerationError::CorruptManifest)?;
        generation.validate()?;
        if generation.id != id {
            return Err(GenerationError::CorruptManifest);
        }
        Ok(generation)
    }

    pub fn activate_staged(&mut self, id: GenerationId) -> Result<(), GenerationError> {
        let generation = self.load_generation(id)?;
        let file = format!("generation-{}.json", id.0);
        let data = read_bounded(&self.root.join(&file)).map_err(|_| GenerationError::Io)?;
        let manifest = Manifest {
            active: id,
            file,
            digest: digest(&data),
            committed: self.committed_entries(),
        };
        let bytes = serde_json::to_vec(&manifest).map_err(|_| GenerationError::InvalidBundle)?;
        atomic_write(&self.root.join("active.json"), &bytes)?;
        self.active = generation.id;
        self.active_digest = Some(manifest.digest);
        Ok(())
    }

    pub fn activate_committed(&mut self, id: GenerationId) -> Result<(), GenerationError> {
        let expected = *self
            .committed
            .get(&id)
            .ok_or(GenerationError::CorruptManifest)?;
        let path = self.root.join(format!("generation-{}.json", id.0));
        let data = read_bounded(&path).map_err(|_| GenerationError::CorruptManifest)?;
        if digest(&data) != expected {
            return Err(GenerationError::CorruptManifest);
        }
        let generation: CognitiveGeneration =
            serde_json::from_slice(&data).map_err(|_| GenerationError::CorruptManifest)?;
        generation.validate()?;
        if generation.id != id {
            return Err(GenerationError::CorruptManifest);
        }
        let manifest = Manifest {
            active: id,
            file: format!("generation-{}.json", id.0),
            digest: expected,
            committed: self.committed_entries(),
        };
        let bytes = serde_json::to_vec(&manifest).map_err(|_| GenerationError::InvalidBundle)?;
        atomic_write(&self.root.join("active.json"), &bytes)?;
        self.active = id;
        self.active_digest = Some(expected);
        Ok(())
    }

    pub fn finalize_commit(&mut self, id: GenerationId) -> Result<(), GenerationError> {
        if id != self.active {
            return Err(GenerationError::InvalidBundle);
        }
        let path = self.root.join(format!("generation-{}.json", id.0));
        let data = read_bounded(&path).map_err(|_| GenerationError::CorruptManifest)?;
        let actual = digest(&data);
        if self.active_digest != Some(actual) {
            return Err(GenerationError::CorruptManifest);
        }
        if let Some(existing) = self.committed.get(&id) {
            if *existing != actual {
                return Err(GenerationError::CorruptManifest);
            }
            return Ok(());
        }
        self.committed.insert(id, actual);
        let manifest = Manifest {
            active: id,
            file: format!("generation-{}.json", id.0),
            digest: actual,
            committed: self.committed_entries(),
        };
        let bytes = serde_json::to_vec(&manifest).map_err(|_| GenerationError::InvalidBundle)?;
        if let Err(error) = atomic_write(&self.root.join("active.json"), &bytes) {
            self.committed.remove(&id);
            return Err(error);
        }
        Ok(())
    }

    pub fn is_committed(&self, id: GenerationId) -> bool {
        self.committed.contains_key(&id)
    }

    pub fn load_committed_generation(
        &self,
        id: GenerationId,
    ) -> Result<CognitiveGeneration, GenerationError> {
        if !self.is_committed(id) {
            return Err(GenerationError::CorruptManifest);
        }
        self.load_generation(id)
    }

    /// Remove only an uncommitted staged artifact. Active generations are
    /// immutable and rollback targets are retained; callers use this for a
    /// candidate that never crossed MutationAuthority or for crash recovery of
    /// a manifest that was explicitly rolled back to the persisted authority.
    pub fn discard_staged(&self, id: GenerationId) -> Result<(), GenerationError> {
        if id == self.active || self.is_committed(id) {
            return Err(GenerationError::InvalidBundle);
        }
        let path = self.root.join(format!("generation-{}.json", id.0));
        if path.exists() {
            fs::remove_file(path).map_err(|_| GenerationError::Io)?;
        }
        Ok(())
    }

    fn committed_entries(&self) -> Vec<CommittedGeneration> {
        let mut entries: Vec<_> = self
            .committed
            .iter()
            .map(|(id, digest)| CommittedGeneration {
                id: *id,
                digest: *digest,
            })
            .collect();
        entries.sort_by_key(|entry| entry.id.0);
        entries
    }
}

fn atomic_write(path: &Path, data: &[u8]) -> Result<(), GenerationError> {
    let temporary = path.with_extension("tmp");
    fs::write(&temporary, data).map_err(|_| GenerationError::Io)?;
    fs::rename(temporary, path).map_err(|_| GenerationError::Io)
}

fn read_active_bundle(root: &Path) -> Result<(Manifest, CognitiveGeneration), GenerationError> {
    let manifest: Manifest = serde_json::from_slice(
        &read_bounded(&root.join("active.json")).map_err(|_| GenerationError::Io)?,
    )
    .map_err(|_| GenerationError::CorruptManifest)?;
    let expected_file = format!("generation-{}.json", manifest.active.0);
    if manifest.file != expected_file {
        return Err(GenerationError::CorruptManifest);
    }
    let data =
        read_bounded(&root.join(&manifest.file)).map_err(|_| GenerationError::CorruptManifest)?;
    if digest(&data) != manifest.digest {
        return Err(GenerationError::CorruptManifest);
    }
    let generation: CognitiveGeneration =
        serde_json::from_slice(&data).map_err(|_| GenerationError::CorruptManifest)?;
    generation.validate()?;
    if generation.id != manifest.active {
        return Err(GenerationError::CorruptManifest);
    }
    for entry in &manifest.committed {
        let file = root.join(format!("generation-{}.json", entry.id.0));
        let bytes = read_bounded(&file).map_err(|_| GenerationError::CorruptManifest)?;
        if digest(&bytes) != entry.digest {
            return Err(GenerationError::CorruptManifest);
        }
        let historical: CognitiveGeneration =
            serde_json::from_slice(&bytes).map_err(|_| GenerationError::CorruptManifest)?;
        historical.validate()?;
        if historical.id != entry.id {
            return Err(GenerationError::CorruptManifest);
        }
    }
    Ok((manifest, generation))
}

fn read_bounded(path: &Path) -> Result<Vec<u8>, std::io::Error> {
    let metadata = fs::metadata(path)?;
    if metadata.len() > MAX_BUNDLE_BYTES as u64 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "cognitive generation artifact is too large",
        ));
    }
    fs::read(path)
}

fn digest(data: &[u8]) -> u64 {
    data.iter().fold(0xcbf29ce484222325_u64, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x100000001b3)
    })
}

#[cfg(test)]
#[path = "cognitive_generation_understanding_tests.rs"]
mod understanding_admission_tests;

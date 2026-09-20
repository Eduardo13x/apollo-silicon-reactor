//! Atomic complete-generation persistence for the unified cognitive model.

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::engine::rsi::GenerationId;
use crate::engine::unified_cognitive_learning::UnifiedLearningState;

pub const HEAD_COUNT: usize = 10;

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
        }
    }

    pub fn with_learning(mut self, learning: UnifiedLearningState) -> Self {
        self.learning = learning;
        self
    }

    pub fn validate(&self) -> Result<(), GenerationError> {
        if self.feature_schema == 0 {
            return Err(GenerationError::InvalidBundle);
        }
        if self.head_generations.iter().any(|head| *head != self.id) {
            return Err(GenerationError::MixedGeneration);
        }
        if self
            .head_authority
            .iter()
            .any(|value| !value.is_finite() || !(0.0..=1.0).contains(value))
        {
            return Err(GenerationError::InvalidBundle);
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Manifest {
    active: GenerationId,
    file: String,
    digest: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GenerationError {
    MixedGeneration,
    InvalidBundle,
    CorruptManifest,
    Io,
}

pub struct GenerationStore {
    root: PathBuf,
    active: GenerationId,
}

impl GenerationStore {
    pub fn open(root: impl AsRef<Path>) -> Result<Self, GenerationError> {
        let root = root.as_ref().to_path_buf();
        fs::create_dir_all(&root).map_err(|_| GenerationError::Io)?;
        let manifest_path = root.join("active.json");
        let active = if manifest_path.exists() {
            read_active_bundle(&root)?.id
        } else {
            GenerationId(0)
        };
        Ok(Self { root, active })
    }

    pub fn active_generation(&self) -> GenerationId {
        self.active
    }

    pub fn load_active(&self) -> Result<Option<CognitiveGeneration>, GenerationError> {
        if self.active.0 == 0 && !self.root.join("active.json").exists() {
            return Ok(None);
        }
        let generation = read_active_bundle(&self.root)?;
        if generation.id != self.active {
            return Err(GenerationError::CorruptManifest);
        }
        Ok(Some(generation))
    }

    pub fn stage(&self, generation: CognitiveGeneration) -> Result<(), GenerationError> {
        generation.validate()?;
        let data = serde_json::to_vec(&generation).map_err(|_| GenerationError::InvalidBundle)?;
        atomic_write(
            &self
                .root
                .join(format!("generation-{}.json", generation.id.0)),
            &data,
        )
    }

    pub fn activate(&mut self, generation: CognitiveGeneration) -> Result<(), GenerationError> {
        generation.validate()?;
        self.stage(generation.clone())?;
        let file = format!("generation-{}.json", generation.id.0);
        let data = fs::read(self.root.join(&file)).map_err(|_| GenerationError::Io)?;
        let manifest = Manifest {
            active: generation.id,
            file,
            digest: digest(&data),
        };
        let bytes = serde_json::to_vec(&manifest).map_err(|_| GenerationError::InvalidBundle)?;
        atomic_write(&self.root.join("active.json"), &bytes)?;
        self.active = generation.id;
        Ok(())
    }
}

fn atomic_write(path: &Path, data: &[u8]) -> Result<(), GenerationError> {
    let temporary = path.with_extension("tmp");
    fs::write(&temporary, data).map_err(|_| GenerationError::Io)?;
    fs::rename(temporary, path).map_err(|_| GenerationError::Io)
}

fn read_active_bundle(root: &Path) -> Result<CognitiveGeneration, GenerationError> {
    let manifest: Manifest = serde_json::from_slice(
        &fs::read(root.join("active.json")).map_err(|_| GenerationError::Io)?,
    )
    .map_err(|_| GenerationError::CorruptManifest)?;
    let data = fs::read(root.join(&manifest.file)).map_err(|_| GenerationError::CorruptManifest)?;
    if digest(&data) != manifest.digest {
        return Err(GenerationError::CorruptManifest);
    }
    let generation: CognitiveGeneration =
        serde_json::from_slice(&data).map_err(|_| GenerationError::CorruptManifest)?;
    generation.validate()?;
    if generation.id != manifest.active {
        return Err(GenerationError::CorruptManifest);
    }
    Ok(generation)
}

fn digest(data: &[u8]) -> u64 {
    data.iter().fold(0xcbf29ce484222325_u64, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x100000001b3)
    })
}

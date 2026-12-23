use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::forecast::ForecastBook;
use super::investigation::{InvestigationSummary, MAX_INVESTIGATION_HISTORY};
use super::runtime::MachineUnderstandingRuntime;
use super::technical_tasks::{
    valid_terminal_history, TechnicalTaskTerminal, MAX_TECHNICAL_TERMINALS,
};
use super::types::{EpisodeSummary, UnderstandingOrigin, MAX_EPISODES, SCHEMA_VERSION};

pub const MAX_CHECKPOINT_BYTES: usize = 8 * 1024 * 1024;

/// A checkpoint may contain gaps (a cold restart deliberately reserves a
/// holdout ordinal without generating an episode). It may NOT contain zero,
/// repeated, reversed or exhausted ordinals, which could alias independent
/// heldout outcomes or saturate to the same ID on a later genuine episode.
fn valid_episode_history(episodes: &[EpisodeSummary]) -> bool {
    episodes.len() <= MAX_EPISODES
        && episodes.iter().all(|episode| {
            episode.id > 0 && episode.id < u64::MAX - 2 && episode.began_ns <= episode.ended_ns
        })
        && episodes.windows(2).all(|pair| pair[0].id < pair[1].id)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MachineUnderstandingCheckpoint {
    pub schema_version: u16,
    pub origin: UnderstandingOrigin,
    #[serde(deserialize_with = "bounded_episodes")]
    pub episodes: Vec<EpisodeSummary>,
    pub forecasts: ForecastBook,
    /// Terminal diagnostics only. No active work, grants, clocks, user data,
    /// optimizer authority or causally verified outcomes survive restart.
    #[serde(default, deserialize_with = "bounded_investigations")]
    pub investigations: Vec<InvestigationSummary>,
    /// Closed read-only utility-worker jobs only; no live permit or trust
    /// in an old daemon's source generation after cold restore.
    #[serde(default, deserialize_with = "bounded_technical_tasks")]
    pub technical_tasks: Vec<TechnicalTaskTerminal>,
}

#[derive(Serialize, Deserialize)]
struct CheckpointEnvelope {
    digest: u64,
    payload: Vec<u8>,
}

/// Single-writer, portable checkpoint. No active SourcePermit, live PID,
/// producer sequence or monotonic freshness is persisted across daemon epoch.
pub struct UnderstandingStore {
    directory: PathBuf,
}

impl UnderstandingStore {
    pub fn new(directory: impl Into<PathBuf>) -> Self {
        Self {
            directory: directory.into(),
        }
    }

    pub fn save(&self, runtime: &MachineUnderstandingRuntime) -> std::io::Result<()> {
        self.save_checkpoint(MachineUnderstandingCheckpoint {
            schema_version: SCHEMA_VERSION,
            origin: runtime.origin(),
            episodes: runtime.historical_episodes(),
            forecasts: runtime.forecasts_for_checkpoint(),
            investigations: runtime.investigations_for_checkpoint(),
            technical_tasks: runtime.technical_tasks_for_checkpoint(),
        })
    }

    pub fn save_checkpoint(
        &self,
        checkpoint: MachineUnderstandingCheckpoint,
    ) -> std::io::Result<()> {
        if !valid_episode_history(&checkpoint.episodes) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "invalid historical episode IDs",
            ));
        }
        let payload = serde_json::to_vec(&checkpoint)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        if payload.len() > MAX_CHECKPOINT_BYTES / 2 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "checkpoint too large",
            ));
        }
        let bytes = serde_json::to_vec(&CheckpointEnvelope {
            digest: digest(&payload),
            payload,
        })
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        if bytes.len() > MAX_CHECKPOINT_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "serialized checkpoint too large",
            ));
        }
        fs::create_dir_all(&self.directory)?;
        self.validate_directory()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&self.directory, fs::Permissions::from_mode(0o700))?;
        }
        let temporary = self.directory.join("checkpoint.stage");
        let active = self.directory.join("checkpoint.json");
        let previous = self.directory.join("checkpoint.prev.json");
        let mut options = OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        let mut file = options.open(&temporary)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        if active.exists() {
            fs::rename(&active, &previous)?;
        }
        fs::rename(&temporary, &active)?;
        if let Ok(directory) = fs::File::open(&self.directory) {
            let _ = directory.sync_all();
        }
        Ok(())
    }

    pub fn load(
        &self,
        expected: UnderstandingOrigin,
    ) -> std::io::Result<Option<MachineUnderstandingCheckpoint>> {
        if !self.directory.exists() {
            return Ok(None);
        }
        self.validate_directory()?;
        for name in ["checkpoint.json", "checkpoint.prev.json"] {
            let path = self.directory.join(name);
            if !path.exists() {
                continue;
            }
            if let Ok(checkpoint) = read_one(&path, expected) {
                return Ok(Some(checkpoint));
            }
        }
        Ok(None)
    }

    fn validate_directory(&self) -> std::io::Result<()> {
        let metadata = fs::symlink_metadata(&self.directory)?;
        if !metadata.is_dir() || metadata.file_type().is_symlink() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "checkpoint path must be a real directory",
            ));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if metadata.uid() != unsafe { libc::geteuid() } {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "checkpoint directory ownership mismatch",
                ));
            }
        }
        Ok(())
    }
}

fn read_one(
    path: &Path,
    expected: UnderstandingOrigin,
) -> std::io::Result<MachineUnderstandingCheckpoint> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_file() || metadata.len() as usize > MAX_CHECKPOINT_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "invalid checkpoint file",
        ));
    }
    let mut bytes = Vec::new();
    let mut reader = OpenOptions::new();
    reader.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        reader.custom_flags(libc::O_NOFOLLOW);
    }
    reader
        .open(path)?
        .take((MAX_CHECKPOINT_BYTES + 1) as u64)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_CHECKPOINT_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "checkpoint oversized",
        ));
    }
    let envelope: CheckpointEnvelope = serde_json::from_slice(&bytes)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    if envelope.payload.len() > MAX_CHECKPOINT_BYTES / 2
        || digest(&envelope.payload) != envelope.digest
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "checkpoint digest mismatch",
        ));
    }
    let checkpoint: MachineUnderstandingCheckpoint = serde_json::from_slice(&envelope.payload)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    if checkpoint.schema_version != SCHEMA_VERSION
        || checkpoint.origin != expected
        || !valid_episode_history(&checkpoint.episodes)
        || checkpoint.investigations.len() > MAX_INVESTIGATION_HISTORY
        || !valid_terminal_history(&checkpoint.technical_tasks)
        || !checkpoint
            .investigations
            .iter()
            .all(InvestigationSummary::well_formed_historical)
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "checkpoint origin or schema mismatch",
        ));
    }
    Ok(checkpoint)
}

impl MachineUnderstandingCheckpoint {
    pub fn capture(runtime: &MachineUnderstandingRuntime) -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            origin: runtime.origin(),
            episodes: runtime.historical_episodes(),
            forecasts: runtime.forecasts_for_checkpoint(),
            investigations: runtime.investigations_for_checkpoint(),
            technical_tasks: runtime.technical_tasks_for_checkpoint(),
        }
    }

    pub fn restore_into(
        self,
        runtime: &mut MachineUnderstandingRuntime,
    ) -> Result<(), &'static str> {
        if self.origin != runtime.origin()
            || self.schema_version != SCHEMA_VERSION
            || !valid_episode_history(&self.episodes)
            || self.investigations.len() > MAX_INVESTIGATION_HISTORY
            || !valid_terminal_history(&self.technical_tasks)
            || !self
                .investigations
                .iter()
                .all(InvestigationSummary::well_formed_historical)
        {
            return Err("checkpoint scope mismatch");
        }
        runtime.restore_history(
            self.episodes,
            self.forecasts,
            self.investigations,
            self.technical_tasks,
        );
        Ok(())
    }
}

fn digest(bytes: &[u8]) -> u64 {
    // Non-cryptographic corruption detector. Security comes from root-owned
    // directory permissions and trusted writer, never this hash.
    let mut value = 0xcbf29ce484222325_u64;
    for byte in bytes {
        value = (value ^ u64::from(*byte)).wrapping_mul(0x100000001b3);
    }
    value
}

fn bounded_episodes<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<EpisodeSummary>, D::Error> {
    use serde::de::{Error, SeqAccess, Visitor};
    struct Episodes;
    impl<'de> Visitor<'de> for Episodes {
        type Value = Vec<EpisodeSummary>;
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("at most 256 episode summaries")
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            let mut episodes = Vec::new();
            while let Some(episode) = seq.next_element()? {
                if episodes.len() >= MAX_EPISODES {
                    return Err(A::Error::custom("too many episodes"));
                }
                episodes.push(episode);
            }
            Ok(episodes)
        }
    }
    deserializer.deserialize_seq(Episodes)
}

fn bounded_investigations<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<InvestigationSummary>, D::Error> {
    use serde::de::{Error, SeqAccess, Visitor};
    struct Bounded;
    impl<'de> Visitor<'de> for Bounded {
        type Value = Vec<InvestigationSummary>;
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("at most 16 terminal observational investigation reports")
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            let mut reports = Vec::new();
            while let Some(report) = seq.next_element::<InvestigationSummary>()? {
                if reports.len() >= MAX_INVESTIGATION_HISTORY {
                    return Err(A::Error::custom("too many investigation reports"));
                }
                reports.push(report);
            }
            Ok(reports)
        }
    }
    deserializer.deserialize_seq(Bounded)
}

fn bounded_technical_tasks<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<TechnicalTaskTerminal>, D::Error> {
    use serde::de::{Error, SeqAccess, Visitor};
    struct Bounded;
    impl<'de> Visitor<'de> for Bounded {
        type Value = Vec<TechnicalTaskTerminal>;
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("at most 32 historical read-only utility-worker terminals")
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            let mut reports = Vec::new();
            while let Some(report) = seq.next_element::<TechnicalTaskTerminal>()? {
                if reports.len() >= MAX_TECHNICAL_TERMINALS {
                    return Err(A::Error::custom("too many technical terminals"));
                }
                if !report.valid_historical() {
                    return Err(A::Error::custom("invalid technical terminal"));
                }
                reports.push(report);
            }
            Ok(reports)
        }
    }
    deserializer.deserialize_seq(Bounded)
}

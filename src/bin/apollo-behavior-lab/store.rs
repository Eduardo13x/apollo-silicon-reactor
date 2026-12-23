//! Explicit, local, per-user persistence for the developer behavior lab.
//! Runtime grants are intentionally never persisted by BehaviorModel.

use std::fmt;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use apollo_engine::engine::behavior_evaluation::{TrialLedger, MAX_TRIAL_STATE_BYTES};
use apollo_engine::engine::personal_behavior::{BehaviorModel, MAX_BEHAVIOR_STATE_BYTES};
use serde::{Deserialize, Serialize};
use serde_json::Value;

const STATE_FILE: &str = "behavior-lab-v1.json";
const LOCK_FILE: &str = ".behavior-lab.lock";
const JOINT_STATE_SCHEMA: u16 = 2;
const MAX_JOINT_STATE_BYTES: usize = MAX_BEHAVIOR_STATE_BYTES + MAX_TRIAL_STATE_BYTES + 4096;

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct JointState {
    schema_version: u16,
    behavior: Value,
    trials: Value,
}

/// Rename has already succeeded, but the parent directory entry could not be
/// synchronized. A caller MUST NOT restore an old in-memory model and write
/// again: the durable state is indeterminate until a fresh validated reopen.
#[derive(Debug)]
struct IndeterminateCommit(io::Error);

impl fmt::Display for IndeterminateCommit {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "state rename succeeded but directory sync failed: {}",
            self.0
        )
    }
}

impl std::error::Error for IndeterminateCommit {}

pub(crate) fn is_indeterminate_commit(error: &io::Error) -> bool {
    error
        .get_ref()
        .and_then(|source| source.downcast_ref::<IndeterminateCommit>())
        .is_some()
}

#[derive(Debug)]
pub struct BehaviorDiskStore {
    pub(super) directory: PathBuf,
    state_path: PathBuf,
    owner_uid: u32,
    // Hold one stable inode for the entire process. Locking state_path would
    // lose exclusion whenever an atomic rename replaced that inode.
    _process_lock: File,
}

impl BehaviorDiskStore {
    pub fn open_default() -> io::Result<Self> {
        let home = std::env::var_os("HOME")
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "missing user home"))?;
        Self::open_for_home(Path::new(&home))
    }

    pub fn open_for_home(home: &Path) -> io::Result<Self> {
        let owner_uid = unsafe { libc::geteuid() };
        if owner_uid == 0 || !home.is_absolute() {
            return Err(private_path_error());
        }
        // Only a caller's app-support folder is selected by the program. This
        // API is not a general arbitrary-file writer or root daemon store.
        let home_metadata = fs::symlink_metadata(home)?;
        if !home_metadata.file_type().is_dir()
            || home_metadata.uid() != owner_uid
            || home_metadata.mode() & 0o022 != 0
        {
            return Err(private_path_error());
        }
        // Validate one component at a time before traversing it. A symlink in
        // Library/Application Support must never redirect a create into a
        // shared external directory.
        let library = home.join("Library");
        ensure_owned_directory(&library, owner_uid, false)?;
        let support = library.join("Application Support");
        ensure_owned_directory(&support, owner_uid, false)?;
        let directory = support.join("Apollo");
        ensure_owned_directory(&directory, owner_uid, true)?;
        let lock_path = directory.join(LOCK_FILE);
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&lock_path)?;
        let lock_meta = lock.metadata()?;
        if !lock_meta.file_type().is_file()
            || lock_meta.uid() != owner_uid
            || lock_meta.mode() & 0o777 != 0o600
            || lock_meta.nlink() != 1
        {
            return Err(private_path_error());
        }
        // Fail fast if another process already owns the user profile. This
        // avoids stale copies resurrecting events after forget-source/all.
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "behavior store already open in another session",
            ));
        }
        // Reject a swapped lock path before proceeding; on an untrusted
        // shared path, the file descriptor must still identify this inode.
        let lock_path_meta = fs::symlink_metadata(&lock_path)?;
        if lock_path_meta.ino() != lock_meta.ino() || lock_path_meta.dev() != lock_meta.dev() {
            return Err(private_path_error());
        }
        let state_path = directory.join(STATE_FILE);
        let store = Self {
            directory,
            state_path,
            owner_uid,
            _process_lock: lock,
        };
        store.check_existing_file()?;
        Ok(store)
    }

    // Shared store module is compiled into two binaries; model-only API is
    // still consumed by the manual Lab, not by the Companion binary.
    #[allow(dead_code)]
    pub fn load(&self) -> io::Result<BehaviorModel> {
        self.load_joint().map(|(model, _)| model)
    }

    /// One canonical state file: accept legacy behavior-v1 without writing on
    /// read, and strict composite-v2 with its separately validated trial-v1.
    pub fn load_joint(&self) -> io::Result<(BehaviorModel, TrialLedger)> {
        if !self.state_path.exists() {
            self.check_existing_file()?;
            return Ok((BehaviorModel::default(), TrialLedger::default()));
        }
        self.check_existing_file()?;
        let mut file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&self.state_path)?;
        self.check_metadata(&file.metadata()?)?;
        let mut bytes = Vec::new();
        Read::by_ref(&mut file)
            .take((MAX_JOINT_STATE_BYTES + 1) as u64)
            .read_to_end(&mut bytes)?;
        if bytes.len() > MAX_JOINT_STATE_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "state too large",
            ));
        }
        let utf8 =
            std::str::from_utf8(&bytes).map_err(|_| io::Error::from(io::ErrorKind::InvalidData))?;
        let envelope: Value = serde_json::from_str(utf8).map_err(|_| invalid_state())?;
        if envelope.get("schema_version").and_then(Value::as_u64)
            == Some(u64::from(JOINT_STATE_SCHEMA))
        {
            let joint: JointState =
                serde_json::from_value(envelope).map_err(|_| invalid_state())?;
            let model = BehaviorModel::from_json(&joint.behavior.to_string())
                .map_err(|_| invalid_state())?;
            let trials =
                TrialLedger::from_json(&joint.trials.to_string()).map_err(|_| invalid_state())?;
            if !trials.scopes_registered_in(&model) {
                return Err(invalid_state());
            }
            Ok((model, trials))
        } else {
            let model = BehaviorModel::from_json(utf8).map_err(|_| invalid_state())?;
            Ok((model, TrialLedger::default()))
        }
    }

    /// File contents and the containing directory entry are synchronized
    /// before success is acknowledged. A post-rename sync failure is marked
    /// indeterminate and the caller MUST fail closed instead of rolling back.
    #[allow(dead_code)]
    pub fn save(&self, model: &BehaviorModel) -> io::Result<()> {
        // The Behavior Lab intentionally edits only the model. Preserve
        // unrelated persisted trial records; remove ONLY those whose source
        // registry was forgotten or changed by an explicit Lab import.
        let (_, mut trials) = self.load_joint()?;
        trials.retain_registered_sources(model);
        self.save_joint(model, &trials)
    }

    /// Durable single-snapshot commit of model + outcomes; never separate
    /// files or split an erased model from still-retained trial evidence.
    pub fn save_joint(&self, model: &BehaviorModel, trials: &TrialLedger) -> io::Result<()> {
        self.save_joint_with_parent_sync(model, trials, |directory| {
            File::open(directory)?.sync_all()
        })
    }

    // Injection also permits deterministic fault tests after a successful
    // rename without touching permissions or live user files.
    #[allow(dead_code)]
    pub(crate) fn save_with_parent_sync<F>(
        &self,
        model: &BehaviorModel,
        sync_parent: F,
    ) -> io::Result<()>
    where
        F: FnOnce(&Path) -> io::Result<()>,
    {
        let (_, mut trials) = self.load_joint()?;
        trials.retain_registered_sources(model);
        self.save_joint_with_parent_sync(model, &trials, sync_parent)
    }

    pub(crate) fn save_joint_with_parent_sync<F>(
        &self,
        model: &BehaviorModel,
        trials: &TrialLedger,
        sync_parent: F,
    ) -> io::Result<()>
    where
        F: FnOnce(&Path) -> io::Result<()>,
    {
        self.check_existing_file()?;
        if !trials.scopes_registered_in(model) {
            return Err(invalid_state());
        }
        let behavior: Value = serde_json::from_str(&model.to_json().map_err(|_| invalid_state())?)
            .map_err(|_| invalid_state())?;
        let ledger: Value = serde_json::from_str(&trials.to_json().map_err(|_| invalid_state())?)
            .map_err(|_| invalid_state())?;
        let data = serde_json::to_vec(&JointState {
            schema_version: JOINT_STATE_SCHEMA,
            behavior,
            trials: ledger,
        })
        .map_err(|_| invalid_state())?;
        if data.len() > MAX_JOINT_STATE_BYTES {
            return Err(invalid_state());
        }
        let mut temp_path = None;
        let mut file = None;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(io::Error::other)?
            .as_nanos();
        for attempt in 0..8 {
            let candidate = self.directory.join(format!(
                ".behavior-lab-{}-{now}-{attempt}.tmp",
                std::process::id()
            ));
            match OpenOptions::new()
                .create_new(true)
                .write(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&candidate)
            {
                Ok(created) => {
                    temp_path = Some(candidate);
                    file = Some(created);
                    break;
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
                Err(e) => return Err(e),
            }
        }
        let temporary = temp_path.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::AlreadyExists,
                "cannot allocate temporary state",
            )
        })?;
        let result = (|| {
            let mut opened = file.ok_or_else(|| io::Error::from(io::ErrorKind::Other))?;
            opened.write_all(&data)?;
            opened.sync_all()?;
            drop(opened);
            // Recheck the target immediately before atomic replacement.
            self.check_existing_file()?;
            fs::rename(&temporary, &self.state_path)?;
            sync_parent(&self.directory)
                .map_err(|error| io::Error::other(IndeterminateCommit(error)))
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temporary);
        }
        result
    }

    fn check_existing_file(&self) -> io::Result<()> {
        match fs::symlink_metadata(&self.state_path) {
            Ok(metadata) => self.check_metadata(&metadata),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        }
    }

    fn check_metadata(&self, metadata: &fs::Metadata) -> io::Result<()> {
        if !metadata.file_type().is_file()
            || metadata.uid() != self.owner_uid
            || metadata.mode() & 0o777 != 0o600
            || metadata.nlink() != 1
        {
            return Err(private_path_error());
        }
        if metadata.len() > MAX_JOINT_STATE_BYTES as u64 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "state too large",
            ));
        }
        Ok(())
    }
}

fn invalid_state() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "invalid private behavior/trial state",
    )
}

fn ensure_owned_directory(path: &Path, owner_uid: u32, must_be_private: bool) -> io::Result<()> {
    match DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => (),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
        Err(e) => return Err(e),
    }
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.file_type().is_dir()
        || metadata.uid() != owner_uid
        || metadata.mode() & 0o022 != 0
        || (must_be_private && metadata.mode() & 0o777 != 0o700)
    {
        return Err(private_path_error());
    }
    Ok(())
}

fn private_path_error() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "behavior store requires a private, user-owned directory and file",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use apollo_engine::engine::behavior_evaluation::{
        MetricDirection, ObservedArm, OutcomeMetric, OutcomeOrigin, TrialContract, TrialOutcome,
    };
    use apollo_engine::engine::personal_behavior::{
        BehaviorExample, ExampleOrigin, Feedback, WorkContext, WorkStrategy, WorkTask,
    };
    use serde_json::json;
    use std::os::unix::fs::{symlink, PermissionsExt};
    use tempfile::TempDir;

    fn temporary_store() -> (TempDir, BehaviorDiskStore) {
        let home = TempDir::new().unwrap();
        let store = BehaviorDiskStore::open_for_home(home.path()).unwrap();
        (home, store)
    }

    fn sample_model() -> BehaviorModel {
        let mut model = BehaviorModel::default();
        model.authorize_source("user-demo", 1, true, true).unwrap();
        model
            .learn(BehaviorExample {
                event_id: 1,
                source_id: "user-demo".into(),
                source_revision: 1,
                source_sequence: 1,
                task: WorkTask::Research,
                context: WorkContext::Ambiguous,
                strategy: WorkStrategy::GatherEvidence,
                origin: ExampleOrigin::UserDemonstration,
                feedback: Feedback::Helpful,
            })
            .unwrap();
        model
    }

    fn sample_trials() -> TrialLedger {
        let mut ledger = TrialLedger::default();
        ledger
            .register(TrialContract {
                trial_id: 77,
                source_id: "user-demo".into(),
                source_revision: 1,
                task: WorkTask::Research,
                context: WorkContext::Ambiguous,
                metric: OutcomeMetric::DurationMs,
                direction: MetricDirection::LowerIsBetter,
                minimum_practical_gain: 100.0,
                registered_at_ns: 10,
            })
            .unwrap();
        ledger
            .record(TrialOutcome {
                outcome_id: 31,
                episode_id: 31,
                trial_id: 77,
                source_id: "user-demo".into(),
                source_revision: 1,
                sequence: 1,
                observed_at_ns: 20,
                task: WorkTask::Research,
                context: WorkContext::Ambiguous,
                arm: ObservedArm::Manual,
                origin: OutcomeOrigin::UserReported,
                value: 1000.0,
            })
            .unwrap();
        ledger
    }

    #[test]
    fn s02_save_load_private_and_no_imported_permission() {
        let (_home, store) = temporary_store();
        let model = sample_model();
        store.save(&model).unwrap();
        let metadata = fs::metadata(&store.state_path).unwrap();
        assert_eq!(metadata.mode() & 0o777, 0o600);
        assert_eq!(
            fs::metadata(&store.directory).unwrap().mode() & 0o777,
            0o700
        );
        let mut restored = store.load().unwrap();
        assert_eq!(restored.event_count(), 1);
        assert!(
            restored
                .advise(WorkTask::Research, WorkContext::Ambiguous)
                .insufficient_evidence
        );
        restored
            .authorize_source("user-demo", 1, false, true)
            .unwrap();
        assert_eq!(
            restored
                .advise(WorkTask::Research, WorkContext::Ambiguous)
                .imitation
                .unwrap()
                .strategy,
            WorkStrategy::GatherEvidence
        );
    }

    #[test]
    fn s03_forget_is_persisted() {
        let (_home, store) = temporary_store();
        let mut model = sample_model();
        store.save(&model).unwrap();
        model.forget_source("user-demo");
        store.save(&model).unwrap();
        assert_eq!(store.load().unwrap().event_count(), 0);
    }

    #[test]
    fn s04_bad_or_oversized_state_is_never_overwritten_on_load() {
        let (_home, store) = temporary_store();
        fs::write(&store.state_path, "invalid").unwrap();
        fs::set_permissions(&store.state_path, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(store.load().is_err());
        assert_eq!(fs::read_to_string(&store.state_path).unwrap(), "invalid");
        fs::write(&store.state_path, "x".repeat(MAX_BEHAVIOR_STATE_BYTES + 1)).unwrap();
        assert!(store.load().is_err());
        assert!(fs::metadata(&store.state_path).unwrap().len() > MAX_BEHAVIOR_STATE_BYTES as u64);
    }

    #[test]
    fn s05_symlink_hardlink_and_shared_file_are_rejected() {
        let (_home, store) = temporary_store();
        let outside = store.directory.parent().unwrap().join("other.json");
        fs::write(&outside, "{}").unwrap();
        symlink(&outside, &store.state_path).unwrap();
        assert!(store.load().is_err());
        assert!(store.save(&sample_model()).is_err());
        fs::remove_file(&store.state_path).unwrap();
        fs::hard_link(&outside, &store.state_path).unwrap();
        assert!(store.load().is_err());
        fs::remove_file(&store.state_path).unwrap();
        store.save(&sample_model()).unwrap();
        fs::set_permissions(&store.state_path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(store.load().is_err());
        assert!(store.save(&sample_model()).is_err());
    }

    #[test]
    fn s05_symlinked_or_group_writable_parent_is_rejected_before_creating_children() {
        let home = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        symlink(outside.path(), home.path().join("Library")).unwrap();
        assert!(BehaviorDiskStore::open_for_home(home.path()).is_err());
        assert!(!outside.path().join("Application Support").exists());
        fs::remove_file(home.path().join("Library")).unwrap();
        fs::create_dir(home.path().join("Library")).unwrap();
        fs::set_permissions(
            home.path().join("Library"),
            fs::Permissions::from_mode(0o777),
        )
        .unwrap();
        assert!(BehaviorDiskStore::open_for_home(home.path()).is_err());
        assert!(!home.path().join("Library/Application Support").exists());
    }

    #[test]
    fn s07_second_store_cannot_open_while_first_owns_lock() {
        let (home, store) = temporary_store();
        store.save(&sample_model()).unwrap();
        assert_eq!(
            BehaviorDiskStore::open_for_home(home.path())
                .unwrap_err()
                .kind(),
            io::ErrorKind::WouldBlock
        );
        drop(store);
        let reopened = BehaviorDiskStore::open_for_home(home.path()).unwrap();
        assert_eq!(reopened.load().unwrap().event_count(), 1);
    }

    #[test]
    fn s07_lock_symlink_or_shared_inode_is_never_accepted() {
        let home = TempDir::new().unwrap();
        let store = BehaviorDiskStore::open_for_home(home.path()).unwrap();
        let lock_path = store.directory.join(LOCK_FILE);
        drop(store);
        fs::remove_file(&lock_path).unwrap();
        let external = home.path().join("other-lock");
        fs::write(&external, b"").unwrap();
        symlink(&external, &lock_path).unwrap();
        assert!(BehaviorDiskStore::open_for_home(home.path()).is_err());
        fs::remove_file(&lock_path).unwrap();
        fs::set_permissions(&external, fs::Permissions::from_mode(0o600)).unwrap();
        fs::hard_link(&external, &lock_path).unwrap();
        assert!(BehaviorDiskStore::open_for_home(home.path()).is_err());
    }

    #[test]
    fn s08_post_rename_directory_sync_failure_is_indeterminate_not_rollback_safe() {
        let (home, store) = temporary_store();
        store.save(&sample_model()).unwrap();
        let erased = BehaviorModel::default();
        let error = store
            .save_with_parent_sync(&erased, |_| {
                Err(io::Error::other("injected parent sync error"))
            })
            .unwrap_err();
        assert!(is_indeterminate_commit(&error));
        assert_eq!(store.load().unwrap().event_count(), 0);
        assert!(home
            .path()
            .join("Library/Application Support/Apollo/behavior-lab-v1.json")
            .is_file());
        // Recovery is a new complete snapshot, never a partially serialized
        // mixture of erased and retained examples.
        drop(store);
        let reopened = BehaviorDiskStore::open_for_home(home.path()).unwrap();
        assert_eq!(reopened.load().unwrap().event_count(), 0);
    }

    #[test]
    fn j01_migration_from_legacy_is_atomic_and_never_restores_grants() {
        let (_home, store) = temporary_store();
        let legacy = sample_model().to_json().unwrap();
        fs::write(&store.state_path, &legacy).unwrap();
        fs::set_permissions(&store.state_path, fs::Permissions::from_mode(0o600)).unwrap();
        let (model, trials) = store.load_joint().unwrap();
        assert_eq!(model.event_count(), 1);
        assert_eq!(trials.trial_count(), 0);
        assert_eq!(fs::read_to_string(&store.state_path).unwrap(), legacy);
        assert!(
            model
                .advise(WorkTask::Research, WorkContext::Ambiguous)
                .insufficient_evidence
        );
        store.save_joint(&model, &trials).unwrap();
        let bytes = fs::read_to_string(&store.state_path).unwrap();
        let document: Value = serde_json::from_str(&bytes).unwrap();
        assert_eq!(document["schema_version"], 2);
        let (mut reopened, persisted_trials) = store.load_joint().unwrap();
        assert_eq!(reopened.event_count(), 1);
        assert_eq!(persisted_trials.trial_count(), 0);
        assert!(
            reopened
                .advise(WorkTask::Research, WorkContext::Ambiguous)
                .insufficient_evidence
        );
        reopened
            .authorize_source("user-demo", 1, false, true)
            .unwrap();
        assert!(reopened
            .advise(WorkTask::Research, WorkContext::Ambiguous)
            .imitation
            .is_some());
    }

    #[test]
    fn j02_j04_joint_snapshot_survives_lab_model_save_and_prunes_after_forget() {
        let (_home, store) = temporary_store();
        let mut model = sample_model();
        let trials = sample_trials();
        store.save_joint(&model, &trials).unwrap();
        let (mut restored, persisted) = store.load_joint().unwrap();
        assert_eq!(persisted.trial_count(), 1);
        assert_eq!(persisted.outcome_count(), 1);
        assert!(
            restored
                .advise(WorkTask::Research, WorkContext::Ambiguous)
                .insufficient_evidence
        );
        restored
            .authorize_source("user-demo", 1, true, true)
            .unwrap();
        store.save(&restored).unwrap();
        assert_eq!(store.load_joint().unwrap().1.outcome_count(), 1);
        model.forget_source("user-demo");
        store.save(&model).unwrap();
        let (erased_model, erased_trials) = store.load_joint().unwrap();
        assert_eq!(erased_model.event_count(), 0);
        assert_eq!(erased_trials.trial_count(), 0);
        assert_eq!(erased_trials.outcome_count(), 0);
    }

    #[test]
    fn j05_cross_source_corruption_and_unknown_composite_are_rejected_unchanged() {
        let (_home, store) = temporary_store();
        store.save_joint(&sample_model(), &sample_trials()).unwrap();
        let mut value: Value =
            serde_json::from_slice(&fs::read(&store.state_path).unwrap()).unwrap();
        value["trials"]["trials"][0]["source_revision"] = json!(999);
        let corrupted = value.to_string();
        fs::write(&store.state_path, &corrupted).unwrap();
        assert!(store.load_joint().is_err());
        assert_eq!(fs::read_to_string(&store.state_path).unwrap(), corrupted);
        assert!(store.save(&sample_model()).is_err());
        assert_eq!(fs::read_to_string(&store.state_path).unwrap(), corrupted);
        value["schema_version"] = json!(3);
        fs::write(&store.state_path, value.to_string()).unwrap();
        assert!(store.load_joint().is_err());
        value["schema_version"] = json!(2);
        value["unexpected_permission"] = json!(true);
        fs::write(&store.state_path, value.to_string()).unwrap();
        assert!(store.load_joint().is_err());
    }

    #[test]
    fn j06_joint_post_rename_failure_is_indeterminate_and_keeps_complete_pair() {
        let (_home, store) = temporary_store();
        let model = sample_model();
        store.save_joint(&model, &sample_trials()).unwrap();
        let mut erased = model.clone();
        erased.forget_all();
        let mut no_trials = sample_trials();
        no_trials.forget_all();
        let error = store
            .save_joint_with_parent_sync(&erased, &no_trials, |_| {
                Err(io::Error::other("simulated directory fsync failure"))
            })
            .unwrap_err();
        assert!(is_indeterminate_commit(&error));
        let (disk_model, disk_trials) = store.load_joint().unwrap();
        assert_eq!(disk_model.event_count(), 0);
        assert_eq!(disk_trials.trial_count(), 0);
    }
}

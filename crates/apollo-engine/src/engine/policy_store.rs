//! Local policy persistence and bounded configuration loading.
//!
//! This module intentionally contains no prompt construction, model client,
//! API key, or free-form advice parser. Runtime policy changes come from
//! Apollo's measured local learning pipeline.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::engine::types::HardPath;

#[derive(Debug, Clone, Deserialize, Default)]
pub struct RepoConfig {
    #[serde(default)]
    pub history: Option<crate::engine::daemon_metrics_history::HistoryConfig>,
    #[serde(default)]
    pub reflex: ReflexConfig,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ReflexConfig {
    #[serde(default = "default_reflex_enabled")]
    pub enabled: bool,
    #[serde(default = "default_reflex_shadow_cycles")]
    pub shadow_cycles: u64,
}

impl Default for ReflexConfig {
    fn default() -> Self {
        Self {
            enabled: default_reflex_enabled(),
            shadow_cycles: default_reflex_shadow_cycles(),
        }
    }
}

impl ReflexConfig {
    pub fn effective_shadow_cycles(&self) -> u64 {
        self.shadow_cycles.max(500)
    }
}

fn default_reflex_enabled() -> bool {
    true
}

fn default_reflex_shadow_cycles() -> u64 {
    500
}

pub fn load_repo_config(path: &Path) -> RepoConfig {
    let data = match HardPath::read_to_string_limited(path, 1024 * 1024) {
        Ok(data) => data,
        Err(_) => return RepoConfig::default(),
    };
    toml::from_str(&data).unwrap_or_default()
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct LearnedPolicy {
    /// Arc-backed lists make reads O(1); mutation remains copy-on-write.
    pub interactive_patterns: std::sync::Arc<Vec<String>>,
    pub noise_patterns: std::sync::Arc<Vec<String>>,
    pub protected_patterns: std::sync::Arc<Vec<String>>,
    pub learned_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub pattern_weights:
        std::collections::HashMap<String, crate::engine::outcome_tracker::PatternWeight>,
}

pub fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Option<T> {
    let data = HardPath::read_to_string_limited(path, 1024 * 1024).ok()?;
    serde_json::from_str(&data).ok()
}

/// Best-effort atomic JSON write. The committed file is old-or-new, never a
/// partially written document. `fsync` is reserved for crash-critical state.
pub fn write_json_fsync(path: &Path, value: &impl Serialize, mode: Option<u32>, fsync: bool) {
    let _ = HardPath::verify_no_symlink(path);
    if let Some(parent) = path.parent() {
        let _ = HardPath::secure_create_dir_all(parent);
        #[cfg(unix)]
        if unsafe { libc::getuid() } == 0 {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
        }
    }
    if let Ok(json) = serde_json::to_string_pretty(value) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            let tmp_path = path.with_extension("tmp");
            let file_mode = mode.unwrap_or(0o644);
            if let Ok(mut file) = fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(file_mode)
                .open(&tmp_path)
            {
                let wrote = file.write_all(json.as_bytes()).is_ok();
                let synced = !fsync || file.sync_all().is_ok();
                if wrote && synced && fs::rename(&tmp_path, path).is_ok() {
                    return;
                }
                let _ = fs::remove_file(&tmp_path);
            }
        }
        let _ = fs::write(path, json);
    }
}

pub fn write_json(path: &Path, value: &impl Serialize, mode: Option<u32>) {
    write_json_fsync(path, value, mode, false);
}

pub fn write_json_critical(path: &Path, value: &impl Serialize, mode: Option<u32>) {
    write_json_fsync(path, value, mode, true);
}

/// Strict transactional checkpoint for irreplaceable learned state.
static CHECKPOINT_LOCK: Mutex<()> = Mutex::new(());

/// A single ordered transaction covers checkpoint generation inspection and
/// rotation. Native WAL compaction acquires its WAL mutex BEFORE this lock,
/// so no reverse lock acquisition is permitted in this closure.
pub(crate) struct TransactionalCheckpointGuard<'a> {
    _held: MutexGuard<'a, ()>,
}

pub(crate) fn with_transactional_checkpoint_lock<T>(
    op: impl FnOnce(&TransactionalCheckpointGuard<'_>) -> std::io::Result<T>,
) -> std::io::Result<T> {
    let guard = TransactionalCheckpointGuard {
        _held: CHECKPOINT_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()),
    };
    op(&guard)
}

impl TransactionalCheckpointGuard<'_> {
    /// Caller already owns the only transactional checkpoint lock. Calling
    /// the public writer here would recurse into a non-reentrant mutex.
    pub(crate) fn write_json_transactional(
        &self,
        path: &Path,
        value: &impl Serialize,
        mode: Option<u32>,
    ) -> std::io::Result<()> {
        write_json_transactional_locked(path, value, mode)
    }
}

pub fn write_json_transactional(
    path: &Path,
    value: &impl Serialize,
    mode: Option<u32>,
) -> std::io::Result<()> {
    with_transactional_checkpoint_lock(|guard| guard.write_json_transactional(path, value, mode))
}

fn write_json_transactional_locked(
    path: &Path,
    value: &impl Serialize,
    mode: Option<u32>,
) -> std::io::Result<()> {
    write_checkpoint_bytes_locked(path, mode, || {
        serde_json::to_vec_pretty(value).map_err(std::io::Error::other)
    })
}

fn write_checkpoint_bytes_locked(
    path: &Path,
    mode: Option<u32>,
    encode: impl FnOnce() -> std::io::Result<Vec<u8>>,
) -> std::io::Result<()> {
    fn io_other(error: impl std::fmt::Display) -> std::io::Error {
        std::io::Error::other(error.to_string())
    }

    HardPath::verify_no_symlink(path).map_err(io_other)?;
    let parent = path
        .parent()
        .ok_or_else(|| std::io::Error::other("checkpoint path has no parent"))?;
    HardPath::secure_create_dir_all(parent).map_err(io_other)?;
    let json = encode()?;
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| std::io::Error::other("checkpoint path has no UTF-8 file name"))?;
    let tmp_path = parent.join(format!(".{file_name}.new"));
    let previous_path = parent.join(format!("{file_name}.previous"));
    let previous_tmp = parent.join(format!(".{file_name}.previous.new"));
    for candidate in [&tmp_path, &previous_path, &previous_tmp] {
        HardPath::verify_no_symlink(candidate).map_err(io_other)?;
    }

    #[cfg(unix)]
    fn write_synced(path: &Path, bytes: &[u8], mode: u32) -> std::io::Result<()> {
        use std::os::unix::fs::OpenOptionsExt;
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(mode)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)?;
        file.write_all(bytes)?;
        file.sync_all()
    }
    #[cfg(not(unix))]
    fn write_synced(path: &Path, bytes: &[u8], _mode: u32) -> std::io::Result<()> {
        fs::write(path, bytes)
    }

    let mode = mode.unwrap_or(0o600);
    if path.exists() {
        if previous_tmp.exists() {
            fs::remove_file(&previous_tmp)?;
        }
        if fs::hard_link(path, &previous_tmp).is_err() {
            let previous = fs::read(path)?;
            write_synced(&previous_tmp, &previous, mode)?;
        }
        fs::rename(&previous_tmp, &previous_path)?;
    }
    if let Err(error) = write_synced(&tmp_path, &json, mode)
        .and_then(|()| fs::rename(&tmp_path, path))
        .and_then(|()| fs::File::open(parent)?.sync_all())
    {
        let _ = fs::remove_file(&tmp_path);
        let _ = fs::remove_file(&previous_tmp);
        return Err(error);
    }
    Ok(())
}

/// LearnedState has physical undo receipts whose capture order matters across
/// post-retirement WAL garbage collection. Keep a distinct entrypoint from
/// generic transactional JSON (which is also used for native prewrite WAL).
#[derive(Deserialize)]
struct LearnedUndoClockProbe {
    #[serde(default)]
    effect_ledger: Option<LearnedUndoClock>,
}

#[derive(Deserialize)]
struct LearnedUndoClock {
    boot_id: Option<u64>,
    captured_monotonic_ns: Option<u64>,
}

/// A stale writer can capture an undo BEFORE the syscall finishes and resume
/// AFTER both checkpoint generations and the WAL tombstone have been pruned.
/// Never rotate that earlier capture back onto disk. Check BOTH recoverable
/// generations under the same transactional lock as the eventual rename.
fn verify_learned_undo_capture_does_not_regress(
    path: &Path,
    incoming: &LearnedUndoClockProbe,
) -> std::io::Result<()> {
    fn io_other(error: impl std::fmt::Display) -> std::io::Error {
        std::io::Error::other(error.to_string())
    }
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| io_other("missing learned checkpoint filename"))?;
    let backup = path.with_file_name(format!("{name}.previous"));
    let mut primary_proves_recovery = false;
    for generation in [path, backup.as_path()] {
        HardPath::verify_no_symlink(generation).map_err(io_other)?;
        let metadata = match fs::symlink_metadata(generation) {
            Ok(meta) => meta,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        if !metadata.is_file() || metadata.len() > 64 * 1024 * 1024 {
            return Err(io_other(
                "unbounded or non-regular learned checkpoint generation",
            ));
        }
        let old_bytes = fs::read(generation)?;
        let old: LearnedUndoClockProbe = match serde_json::from_slice(&old_bytes) {
            Ok(value) => value,
            Err(_) if generation == backup.as_path() && primary_proves_recovery => {
                // The transactional writer replaces `.previous` with the
                // ALREADY-validated primary before committing the new state.
                // A corrupt backup is therefore safely healable, but only if
                // the primary itself independently proves physical ordering.
                continue;
            }
            Err(error) => return Err(io_other(error)),
        };
        let Some(previous) = old.effect_ledger else {
            continue;
        };
        let Some(proposed) = incoming.effect_ledger.as_ref() else {
            return Err(io_other(
                "learned checkpoint would drop persisted native undo provenance",
            ));
        };
        if let Some(previous_boot) = previous.boot_id {
            let proposed_boot = proposed.boot_id.ok_or_else(|| {
                io_other("learned checkpoint cannot drop recorded physical OS boot provenance")
            })?;
            if previous_boot == proposed_boot {
                if let Some(prior_ns) = previous.captured_monotonic_ns {
                    if proposed
                        .captured_monotonic_ns
                        .is_none_or(|next_ns| next_ns < prior_ns)
                    {
                        return Err(io_other("stale learned-state physical undo capture cannot overwrite committed checkpoint"));
                    }
                }
            }
        }
        if generation == path
            && previous.boot_id.is_some()
            && previous.captured_monotonic_ns.is_some()
            && proposed.boot_id == previous.boot_id
        {
            primary_proves_recovery = true;
        }
    }
    Ok(())
}

pub(crate) fn write_learned_state_transactional(
    path: &Path,
    value: &impl Serialize,
    mode: Option<u32>,
) -> std::io::Result<()> {
    with_transactional_checkpoint_lock(|guard| {
        let bytes = serde_json::to_vec(value).map_err(std::io::Error::other)?;
        let new: LearnedUndoClockProbe =
            serde_json::from_slice(&bytes).map_err(std::io::Error::other)?;
        verify_learned_undo_capture_does_not_regress(path, &new)?;
        guard.write_json_transactional(path, value, mode)
    })
}

pub(crate) fn write_learned_state_single_encoding(
    path: &Path,
    value: &impl Serialize,
    mode: Option<u32>,
) -> std::io::Result<()> {
    with_transactional_checkpoint_lock(|_guard| {
        // Check the undo provenance of the exact bytes being committed.
        let bytes = serde_json::to_vec_pretty(value).map_err(std::io::Error::other)?;
        let new: LearnedUndoClockProbe =
            serde_json::from_slice(&bytes).map_err(std::io::Error::other)?;
        verify_learned_undo_capture_does_not_regress(path, &new)?;
        write_checkpoint_bytes_locked(path, mode, || Ok(bytes))
    })
}

#[cfg(test)]
mod wake_checkpoint_encoding_tests {
    use super::*;
    use std::cell::Cell;

    struct Counted<'a>(&'a Cell<u32>, serde_json::Value);

    impl Serialize for Counted<'_> {
        fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            self.0.set(self.0.get() + 1);
            self.1.serialize(serializer)
        }
    }

    fn state(clock: u64, payload: &str) -> serde_json::Value {
        serde_json::json!({
            "version": 1, "payload": payload,
            "effect_ledger": {"boot_id": 3, "captured_monotonic_ns": clock}
        })
    }

    #[test]
    fn candidate_encodes_once_and_commits_identical_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("control.json");
        let b = dir.path().join("trial.json");
        let counter = Cell::new(0);
        for clock in [17, 18] {
            let value = Counted(&counter, state(clock, "one state"));
            write_learned_state_transactional(&a, &value, Some(0o600)).unwrap();
            assert_eq!(counter.replace(0), 2);
            write_learned_state_single_encoding(&b, &value, Some(0o600)).unwrap();
            assert_eq!(counter.replace(0), 1);
        }
        for suffix in ["json", "json.previous"] {
            assert_eq!(
                fs::read(a.with_extension(suffix)).unwrap(),
                fs::read(b.with_extension(suffix)).unwrap()
            );
        }
        let before = fs::read(&b).unwrap();
        assert!(write_learned_state_single_encoding(&b, &state(16, "stale"), None).is_err());
        assert_eq!(fs::read(&b).unwrap(), before);
    }

    #[test]
    #[ignore = "manual on-host filesystem crossover, not a physical wake"]
    fn benchmark_current_and_candidate_checkpoint_on_host() {
        use std::time::Instant;

        let folder = tempfile::tempdir().unwrap();
        let paths = [
            folder.path().join("baseline.json"),
            folder.path().join("candidate.json"),
        ];
        type StateWriter = fn(&Path, &serde_json::Value, Option<u32>) -> std::io::Result<()>;
        let writers: [StateWriter; 2] = [
            write_learned_state_transactional,
            write_learned_state_single_encoding,
        ];
        for count in [8_192, 65_536] {
            let mut fixture = state(77, "");
            fixture["examples"] = (0..count)
                .map(|i| serde_json::json!({"row": i, "sample": [2, 1, i % 137], "valid": i % 2 == 0}))
                .collect::<Vec<_>>()
                .into();
            for (writer, path) in writers.into_iter().zip(&paths) {
                writer(path, &fixture, None).unwrap();
            }
            let mut times = [Vec::new(), Vec::new()];
            for pair in 0..12 {
                for arm in [pair % 2, 1 - pair % 2] {
                    let start = Instant::now();
                    writers[arm](&paths[arm], &fixture, None).unwrap();
                    times[arm].push(start.elapsed().as_secs_f64() * 1000.0);
                }
            }
            let mut difference: Vec<_> =
                times[0].iter().zip(&times[1]).map(|(a, b)| a - b).collect();
            let median = |samples: &mut [f64]| {
                samples.sort_by(f64::total_cmp);
                (samples[5] + samples[6]) / 2.0
            };
            println!("checkpoint_fs bytes={} pairs=12 baseline_ms={:.3} candidate_ms={:.3} paired_gain_ms={:.3}",
                fs::metadata(&paths[0]).unwrap().len(), median(&mut times[0]), median(&mut times[1]),
                median(&mut difference));
            assert_eq!(fs::read(&paths[0]).unwrap(), fs::read(&paths[1]).unwrap());
        }
    }
}

pub fn delete_file_best_effort(path: &Path) {
    if HardPath::verify_no_symlink(path).is_ok() {
        let _ = fs::remove_file(path);
    }
}

pub fn policy_path_root(is_root: bool) -> PathBuf {
    if is_root {
        PathBuf::from("/var/lib/apollo/learned_policy.json")
    } else {
        PathBuf::from("/tmp/apollo-learned_policy.json")
    }
}

pub fn pending_trial_path(is_root: bool) -> PathBuf {
    if is_root {
        PathBuf::from("/var/lib/apollo/pending_trial.json")
    } else {
        PathBuf::from("/tmp/apollo-pending_trial.json")
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FeedbackEntry {
    pub at: DateTime<Utc>,
    pub rating: String,
    pub note: Option<String>,
}

pub fn append_jsonl(path: &Path, value: &impl Serialize) {
    if HardPath::verify_no_symlink(path).is_err() {
        return;
    }
    if let Some(parent) = path.parent() {
        if HardPath::secure_create_dir_all(parent).is_err() {
            return;
        }
    }
    #[cfg(unix)]
    let open_result = {
        use std::os::unix::fs::OpenOptionsExt;
        fs::OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(path)
    };
    #[cfg(not(unix))]
    let open_result = fs::OpenOptions::new().create(true).append(true).open(path);
    if let Ok(mut file) = open_result {
        if let Ok(line) = serde_json::to_string(value) {
            let _ = writeln!(file, "{line}");
        }
    }
}

pub fn feedback_path_root(is_root: bool) -> PathBuf {
    if is_root {
        PathBuf::from("/var/lib/apollo/learn/feedback.jsonl")
    } else {
        PathBuf::from("/tmp/apollo-feedback.jsonl")
    }
}

/// Paths retained only so an upgraded daemon can delete old Teacher secrets.
pub fn legacy_teacher_paths(is_root: bool) -> (PathBuf, PathBuf) {
    if is_root {
        (
            PathBuf::from("/var/lib/apollo/llm_state.json"),
            PathBuf::from("/var/lib/apollo/llm_api_key"),
        )
    } else {
        (
            PathBuf::from("/tmp/apollo-llm_state.json"),
            PathBuf::from("/tmp/apollo-llm_api_key"),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_llm_config_is_ignored_while_history_still_loads() {
        let config: RepoConfig = toml::from_str(
            r#"
[llm]
enabled = true
endpoint = "http://127.0.0.1:8080"

[history]
enabled = false
"#,
        )
        .expect("unknown legacy table must remain forward-compatible");
        assert_eq!(config.history.expect("history").enabled, Some(false));
    }

    #[test]
    fn learned_policy_json_roundtrips_without_teacher_state() {
        let policy = LearnedPolicy {
            interactive_patterns: std::sync::Arc::new(vec!["Editor".to_string()]),
            noise_patterns: std::sync::Arc::new(vec!["Updater".to_string()]),
            ..LearnedPolicy::default()
        };
        let json = serde_json::to_string(&policy).expect("serialize");
        assert!(!json.contains("suggestion"));
        assert!(!json.contains("prompt"));
        let restored: LearnedPolicy = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(restored.interactive_patterns.as_slice(), ["Editor"]);
    }

    #[test]
    fn reflex_config_defaults_on_and_bounds_shadow_window() {
        let legacy: RepoConfig = toml::from_str("").expect("legacy config");
        assert!(legacy.reflex.enabled);
        assert_eq!(legacy.reflex.shadow_cycles, 500);

        let configured: RepoConfig = toml::from_str(
            r#"
[reflex]
enabled = false
shadow_cycles = 3
"#,
        )
        .expect("reflex config");
        assert!(!configured.reflex.enabled);
        assert_eq!(configured.reflex.effective_shadow_cycles(), 500);
    }
}

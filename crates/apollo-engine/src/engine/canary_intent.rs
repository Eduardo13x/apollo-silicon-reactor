//! What the operator last said about the micro-canary, across restarts.
//!
//! The daemon builds the canary with `new_disabled` on every boot, for a good
//! reason stated at the construction site: a binary that merely contains the
//! micro-canary has to be indistinguishable from the baseline, so enabling it
//! is a separate explicit act. But nothing recorded that act, so it did not
//! survive a restart — and a deploy is a restart. An operator who turned the
//! canary on before a deploy came back to it off, with no indication that
//! anything had been withdrawn.
//!
//! So the *intent* persists and the *default* does not change. Absent a
//! recorded intent the canary still boots disabled, exactly as before. `Off`
//! is recorded as deliberately as `On`: an operator who switched it off keeps
//! it off across restarts, and a stale `On` from weeks ago cannot outrank it.

use std::path::Path;

use serde::{Deserialize, Serialize};

/// The operator's standing instruction. `Unset` is not `Off` — it means nobody
/// has spoken, which is what makes the shipped default a default rather than a
/// decision somebody made.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum CanaryIntent {
    #[default]
    Unset,
    On,
    Off,
}

impl CanaryIntent {
    /// Whether the canary should be sampling at boot.
    ///
    /// Only an explicit `On` enables it. `Unset` and `Off` both leave the
    /// daemon's disabled default standing, so a corrupt or truncated file
    /// fails towards not experimenting on the user.
    pub const fn enables_at_boot(self) -> bool {
        matches!(self, Self::On)
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unset => "unset",
            Self::On => "on",
            Self::Off => "off",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedIntent {
    #[serde(default)]
    intent: CanaryIntent,
}

/// Read the standing intent. Any failure — missing, unreadable, malformed —
/// answers `Unset`, which leaves the canary off.
pub fn load_intent(path: &Path) -> CanaryIntent {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str::<PersistedIntent>(&raw).ok())
        .map(|persisted| persisted.intent)
        .unwrap_or_default()
}

/// Record the operator's instruction. Written whole via a temporary file and a
/// rename so a crash mid-write cannot leave a file that parses to the wrong
/// answer.
pub fn store_intent(path: &Path, intent: CanaryIntent) -> std::io::Result<()> {
    let body = serde_json::to_string(&PersistedIntent { intent })
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, body)?;
    // The file records an operator instruction about whether Apollo may run
    // experiments on this machine. Nothing here is secret, but nothing here is
    // anyone else's to rewrite either, and the daemon runs as root: a
    // world-writable intent is a way to turn the canary on without asking.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
    }
    std::fs::rename(&tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(unix)]
    fn a_stored_intent_is_not_writable_by_anyone_else() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("apollo-intent-mode-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("canary_intent.json");
        store_intent(&path, CanaryIntent::Off).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode, 0o600,
            "an instruction about whether Apollo may experiment here is not \
             anyone else's to rewrite"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn nobody_having_spoken_is_not_the_same_as_off() {
        assert_eq!(CanaryIntent::default(), CanaryIntent::Unset);
        assert!(!CanaryIntent::Unset.enables_at_boot());
        assert!(!CanaryIntent::Off.enables_at_boot());
        assert!(CanaryIntent::On.enables_at_boot());
    }

    #[test]
    fn an_intent_survives_a_restart() {
        let dir = std::env::temp_dir().join("apollo-canary-intent-roundtrip");
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("canary_intent.json");
        for intent in [CanaryIntent::On, CanaryIntent::Off, CanaryIntent::Unset] {
            store_intent(&path, intent).expect("store");
            assert_eq!(load_intent(&path), intent);
        }
        let _ = std::fs::remove_file(&path);
    }

    /// A file that cannot be trusted must not switch experimentation on.
    #[test]
    fn an_unreadable_intent_leaves_the_canary_off() {
        let dir = std::env::temp_dir().join("apollo-canary-intent-corrupt");
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("canary_intent.json");
        std::fs::write(&path, "{ this is not json").expect("write");
        assert_eq!(load_intent(&path), CanaryIntent::Unset);
        assert!(!load_intent(&path).enables_at_boot());
        let _ = std::fs::remove_file(&path);
        assert_eq!(load_intent(&path), CanaryIntent::Unset);
    }
}

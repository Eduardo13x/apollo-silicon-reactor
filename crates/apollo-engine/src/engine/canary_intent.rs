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
//!
//! The same file now also carries the *experiment's* declaration, for the same
//! reason and kept strictly apart from the operator's switch. They answer
//! different questions — "may Apollo experiment here" and "what is this
//! experiment for" — and one string for both made `unset` mean either.

use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::engine::micro_canary::ExperimentIntent;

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

/// The file holds two different things and they are not interchangeable: what
/// the operator permits, and what the experiment is for.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct PersistedIntent {
    #[serde(default)]
    boost_enabled: bool,
    #[serde(default)]
    intent: CanaryIntent,
    /// The declared experiment, so a restart resumes the one that was running
    /// rather than minting a second under the same name. Absent in every file
    /// written before experiments had to declare themselves, which is why it
    /// defaults rather than failing the parse.
    #[serde(default)]
    experiment: Option<ExperimentIntent>,
}

/// Read the whole file. Any failure — missing, unreadable, malformed —
/// answers the default, which leaves the canary off and undeclared.
fn load(path: &Path) -> PersistedIntent {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str::<PersistedIntent>(&raw).ok())
        .unwrap_or_default()
}

/// Read the standing intent. Any failure — missing, unreadable, malformed —
/// answers `Unset`, which leaves the canary off.
pub fn load_intent(path: &Path) -> CanaryIntent {
    load(path).intent
}

pub fn load_boost_enabled(path: &Path) -> bool {
    load(path).boost_enabled
}

pub fn store_boost_enabled(path: &Path, enabled: bool) -> std::io::Result<()> {
    store(
        path,
        &PersistedIntent {
            boost_enabled: enabled,
            ..load(path)
        },
    )
}

/// Read the declared experiment, holding it to the same completeness rule it
/// was built under. A file that lost a field on the way back is not a
/// declaration, and answering `None` stops the canary rather than running an
/// experiment nobody can read.
pub fn load_experiment(path: &Path) -> Option<ExperimentIntent> {
    load(path)
        .experiment
        .filter(|experiment| experiment.validate().is_ok())
}

/// The experiment the canary runs when it is switched on: restored when one
/// was recorded, otherwise declared now and recorded.
///
/// Both callers — the boot path and the operator's switch — go through here,
/// so an experiment cannot start on one route without the declaration the
/// other route requires.
pub fn ensure_experiment(path: &Path) -> std::io::Result<ExperimentIntent> {
    if let Some(existing) = load_experiment(path) {
        return Ok(existing);
    }
    let declared = ExperimentIntent::standing()
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    store_experiment(path, &declared)?;
    Ok(declared)
}

/// Record the operator's instruction. Written whole via a temporary file and a
/// rename so a crash mid-write cannot leave a file that parses to the wrong
/// answer.
pub fn store_intent(path: &Path, intent: CanaryIntent) -> std::io::Result<()> {
    // Read-modify-write, because the file carries the declared experiment too
    // and writing only the switch would delete it. Flipping the canary off and
    // on again would then silently start a second experiment under the first
    // one's name.
    let persisted = PersistedIntent {
        intent,
        ..load(path)
    };
    store(path, &persisted)
}

/// Record the declared experiment, leaving the operator's instruction alone.
fn store_experiment(path: &Path, experiment: &ExperimentIntent) -> std::io::Result<()> {
    let persisted = PersistedIntent {
        experiment: Some(experiment.clone()),
        ..load(path)
    };
    store(path, &persisted)
}

fn store(path: &Path, persisted: &PersistedIntent) -> std::io::Result<()> {
    let body = serde_json::to_string(persisted)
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
        let path = scratch("canary-intent-roundtrip");
        for intent in [CanaryIntent::On, CanaryIntent::Off, CanaryIntent::Unset] {
            store_intent(&path, intent).expect("store");
            assert_eq!(load_intent(&path), intent);
        }
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn boost_is_separate_additive_consent_and_off_survives_global_toggles() {
        let path = scratch("boost-consent");
        store_intent(&path, CanaryIntent::On).unwrap();
        assert!(!load_boost_enabled(&path));
        store_boost_enabled(&path, true).unwrap();
        store_intent(&path, CanaryIntent::Off).unwrap();
        assert!(load_boost_enabled(&path));
        assert_eq!(load_intent(&path), CanaryIntent::Off);
        store_boost_enabled(&path, false).unwrap();
        store_intent(&path, CanaryIntent::On).unwrap();
        assert!(!load_boost_enabled(&path));
        let _ = std::fs::remove_file(path);
    }

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("apollo-{name}-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("canary_intent.json");
        let _ = std::fs::remove_file(&path);
        path
    }

    /// Test A across a restart: what survives is the declaration, and a
    /// producer rebuilt from it can draw again. Unit-testing the type says
    /// nothing about whether the boot path can reach it.
    #[test]
    fn a_declared_experiment_survives_a_restart_and_the_canary_can_run_again() {
        use crate::engine::exploration_scheduler::{ActionClass, ExplorationArm};
        use crate::engine::micro_canary::{ArmDecision, MicroCanary};
        use crate::engine::telemetry_medallion::ActuatorFamily;

        let path = scratch("canary-experiment-restart");
        store_intent(&path, CanaryIntent::On).expect("the operator switched it on");
        let declared = ensure_experiment(&path).expect("a declaration");

        // Restart: nothing in memory, only the file.
        assert_eq!(load_experiment(&path).as_ref(), Some(&declared));
        assert_eq!(
            load_intent(&path),
            CanaryIntent::On,
            "and the switch is still where the operator left it"
        );

        let mut canary = MicroCanary::new_disabled(7);
        canary.declare_intent(ensure_experiment(&path).expect("restored"));
        canary.enable();
        canary.arm_burst(1, 1);
        assert_ne!(
            canary.offer_with_stratum(
                ActuatorFamily::MarkovPrewarm,
                ActionClass::MarkovPredictedApp,
                ExplorationArm::MarkovCacheOnly,
                "markov_prewarm:predicted_app@cache_only",
                7,
                1,
                1,
            ),
            ArmDecision::Proceed,
            "a restored declaration is a usable one"
        );
        let _ = std::fs::remove_file(&path);
    }

    /// The switch and the declaration share a file and must not overwrite each
    /// other. Flipping the canary off and on would otherwise delete the
    /// experiment and mint a second one under the same name, which would put
    /// two experiments' evidence under one id.
    #[test]
    fn flipping_the_switch_does_not_erase_the_declared_experiment() {
        let path = scratch("canary-experiment-switch");
        let declared = ensure_experiment(&path).expect("a declaration");
        store_intent(&path, CanaryIntent::Off).expect("off");
        store_intent(&path, CanaryIntent::On).expect("on again");
        assert_eq!(
            load_experiment(&path).as_ref(),
            Some(&declared),
            "the switch records the operator, not the experiment"
        );
        assert_eq!(load_intent(&path), CanaryIntent::On);
        let _ = std::fs::remove_file(&path);
    }

    /// An older file has no experiment in it. It must still parse, and must
    /// not be read as a declaration.
    #[test]
    fn a_file_from_before_declarations_still_reads_as_a_switch() {
        let path = scratch("canary-experiment-legacy");
        std::fs::write(&path, r#"{"intent":"on"}"#).expect("write");
        assert_eq!(load_intent(&path), CanaryIntent::On);
        assert_eq!(
            load_experiment(&path),
            None,
            "an operator's switch is not an experiment declaration"
        );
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

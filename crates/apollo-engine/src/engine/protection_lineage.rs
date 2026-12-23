//! Family inheritance for freeze/throttle damage protection.
//!
//! `safety.rs` judges each name in isolation. Chromium-style helpers are
//! protected by the `" Helper"` pattern; the GUI root that owns them is not,
//! unless it sits on a brand allowlist. Helium, Arc, Vivaldi, Opera, Edge,
//! and VS Code's `Code` process were freezeable roots of protected children.
//!
//! Rules (user decision, 2026-09-05):
//! - Upward always: a protected member marks every ancestor, including launchd.
//! - Downward only inside a GUI `.app` bundle (first `.app` in the path).
//! - Lineage only *adds* freeze-forbidden PIDs. It never removes one.
//!
//! The downward bound is "is a `.app` bundle", which is **not** the same as
//! "is a user application": `is_app_bundle_path` accepts
//! `/System/Library/CoreServices/Dock.app` exactly as it accepts
//! `/Applications/Helium.app`. Measured on this host, that is how
//! `com.apple.dock.extra` and `com.apple.dock.external.extra.arm64` inherit
//! Dock's protection — desirable, but wider than the phrase "user GUI"
//! suggests. Apple `.app` trees are small and already mostly protected by
//! name, so the fan-out stays bounded: 738 processes, 289 protected by name,
//! 295 after lineage.

use std::collections::{HashMap, HashSet};

use crate::engine::proc_taskinfo::{enclosing_app_bundle_prefix, is_app_bundle_path};
use crate::engine::safety::freeze_is_permitted;

const KERNEL_PID: u32 = 0;
const LAUNCHD_PID: u32 = 1;
const MAX_PARENT_DEPTH: usize = 20;

/// One process as the lineage pass needs it. Path is optional so callers that
/// already know a PID is not an app bundle can skip `proc_pidpath`.
#[derive(Debug, Clone)]
pub struct LineageSample {
    pub pid: u32,
    pub ppid: u32,
    pub name: String,
    pub path: Option<String>,
}

/// PIDs that must not be frozen after lineage inheritance.
///
/// The returned set is a superset of name-only `freeze_is_permitted` denials.
pub fn freeze_forbidden_pids(
    samples: &[LineageSample],
    policy_protected: &[String],
) -> HashSet<u32> {
    let parents: HashMap<_, _> = samples.iter().map(|s| (s.pid, s.ppid)).collect();
    let ac = crate::engine::safety::cached_policy_protected_ac(policy_protected);
    let mut table = FamilyProtection::default();
    for s in samples {
        table.observe(
            s.pid,
            freeze_is_permitted(&s.name, policy_protected, ac.as_deref()).is_err(),
            s.path.as_deref(),
        );
    }
    table.finish(|pid| parents.get(&pid).copied())
}

/// Cycle-local by design: nothing here survives the current sysinfo snapshot.
#[derive(Default)]
pub(crate) struct FamilyProtection {
    seeds: HashSet<u32>,
    bundles: HashMap<String, (bool, Vec<u32>)>,
}

impl FamilyProtection {
    pub(crate) fn observe(&mut self, pid: u32, protected: bool, path: Option<&str>) {
        if protected {
            self.seeds.insert(pid);
        }
        if let Some((path, prefix)) =
            path.and_then(|p| enclosing_app_bundle_prefix(p).map(|prefix| (p, prefix)))
        {
            let group = self.bundles.entry(prefix.to_owned()).or_default();
            group.0 |= is_app_bundle_path(path);
            group.1.push(pid);
        }
    }

    /// Reuses the same per-cycle bundle groups for action attribution.
    /// Direct PID equality is handled by the caller, even without a path.
    pub(crate) fn foreground_family_pids(&self, foreground_pid: Option<u32>) -> HashSet<u32> {
        let Some(foreground_pid) = foreground_pid else {
            return HashSet::new();
        };
        self.bundles
            .values()
            .find(|(_, members)| members.contains(&foreground_pid))
            .map(|(_, members)| members.iter().copied().collect())
            .unwrap_or_default()
    }

    pub(crate) fn finish(&self, parent_of: impl Fn(u32) -> Option<u32>) -> HashSet<u32> {
        let mut forbidden = self.seeds.clone();
        for &seed in &self.seeds {
            let mut cur = seed;
            for _ in 0..MAX_PARENT_DEPTH {
                let Some(parent) = parent_of(cur) else {
                    break;
                };
                if parent == cur {
                    break;
                }
                forbidden.insert(parent);
                if parent == LAUNCHD_PID || parent == KERNEL_PID {
                    break;
                }
                cur = parent;
            }
        }
        for (gui, members) in self.bundles.values() {
            if *gui && members.iter().any(|pid| forbidden.contains(pid)) {
                forbidden.extend(members.iter().copied());
            }
        }
        forbidden
    }
}
/// True when `pid` is the foreground process or shares its `.app` bundle.
pub fn is_foreground_family(
    pid: u32,
    foreground_pid: Option<u32>,
    samples: &[LineageSample],
) -> bool {
    let Some(fg) = foreground_pid else {
        return false;
    };
    if pid == fg {
        return true;
    }
    let by_pid: HashMap<u32, &LineageSample> = samples.iter().map(|s| (s.pid, s)).collect();
    let Some(fg_prefix) = by_pid
        .get(&fg)
        .and_then(|s| s.path.as_deref())
        .and_then(enclosing_app_bundle_prefix)
    else {
        return false;
    };
    by_pid
        .get(&pid)
        .and_then(|s| s.path.as_deref())
        .and_then(enclosing_app_bundle_prefix)
        == Some(fg_prefix)
}

#[cfg(test)]
mod indexed_tests {
    use super::*;

    #[test]
    fn indexed_inheritance_handles_missing_parent_cycles_and_bundle_siblings() {
        let mut table = FamilyProtection::default();
        let gui = "/Applications/Example.app/Contents/MacOS/App";
        table.observe(14, true, None);
        table.observe(11, true, None);
        table.observe(10, false, Some(gui));
        table.observe(12, false, Some(gui));
        table.observe(13, false, None);
        let parents = HashMap::from([(11, 10), (10, 11), (14, 99), (13, 10)]);
        let protected = table.finish(|pid| parents.get(&pid).copied());
        assert_eq!(protected, HashSet::from([10, 11, 12, 14, 99]));
    }

    #[test]
    fn foreground_family_is_snapshot_scoped_even_when_pid_is_reused() {
        let gui = "/Applications/Example.app/Contents/MacOS/App";
        let helper =
            "/Applications/Example.app/Contents/Frameworks/Helper.app/Contents/MacOS/Helper";
        let other = "/Applications/Other.app/Contents/MacOS/Other";
        let mut first_cycle = FamilyProtection::default();
        first_cycle.observe(10, false, Some(gui));
        first_cycle.observe(11, true, Some(helper));
        first_cycle.observe(12, false, Some(other));
        assert_eq!(
            first_cycle.foreground_family_pids(Some(10)),
            HashSet::from([10, 11])
        );
        assert!(first_cycle.foreground_family_pids(Some(99)).is_empty());
        assert!(first_cycle.foreground_family_pids(None).is_empty());
        let _ = first_cycle.finish(|pid| (pid == 11).then_some(10));

        // Same numeric PID belongs to a different bundle after a wake/restart.
        let mut next_cycle = FamilyProtection::default();
        next_cycle.observe(10, false, Some(other));
        next_cycle.observe(11, false, Some(helper));
        assert_eq!(
            next_cycle.foreground_family_pids(Some(10)),
            HashSet::from([10])
        );
        assert!(next_cycle.finish(|_| None).is_empty());
    }
}

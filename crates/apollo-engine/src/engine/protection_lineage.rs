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
    let by_pid: HashMap<u32, &LineageSample> = samples.iter().map(|s| (s.pid, s)).collect();

    // One compiled automaton for the whole table. Passing `None` makes
    // `classify_protection_canonical` lowercase every pattern for every name:
    // measured on this host, 732 processes × 104 patterns cost 6.08 ms against
    // 0.239 ms with the automaton, same 285 denials. `cached_policy_protected_ac`
    // also survives across cycles, so the build is not paid per call.
    let ac = crate::engine::safety::cached_policy_protected_ac(policy_protected);
    let mut forbidden: HashSet<u32> = samples
        .iter()
        .filter(|s| freeze_is_permitted(&s.name, policy_protected, ac.as_deref()).is_err())
        .map(|s| s.pid)
        .collect();
    let base = forbidden.clone();

    // Upward: every ancestor of a protected member, including launchd/kernel
    // if the walk reaches them. System trees do not fan out from here.
    let seeds: Vec<u32> = forbidden.iter().copied().collect();
    for pid in seeds {
        let mut cur = pid;
        for _ in 0..MAX_PARENT_DEPTH {
            let Some(sample) = by_pid.get(&cur) else {
                break;
            };
            let parent = sample.ppid;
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

    // Downward: only groups that share a user GUI bundle prefix.
    let mut groups: HashMap<&str, Vec<u32>> = HashMap::new();
    for sample in samples {
        if let Some(path) = sample.path.as_deref() {
            if let Some(prefix) = enclosing_app_bundle_prefix(path) {
                groups.entry(prefix).or_default().push(sample.pid);
            }
        }
    }
    for members in groups.into_values() {
        let user_gui = members.iter().any(|pid| {
            by_pid
                .get(pid)
                .and_then(|s| s.path.as_deref())
                .is_some_and(is_app_bundle_path)
        });
        if !user_gui {
            continue;
        }
        if members.iter().any(|pid| forbidden.contains(pid)) {
            forbidden.extend(members);
        }
    }

    debug_assert!(
        base.is_subset(&forbidden),
        "lineage must be monotonic: it may only add freeze protection"
    );
    let _ = base;
    forbidden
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

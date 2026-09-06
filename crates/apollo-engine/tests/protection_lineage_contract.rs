//! F2: freeze protection inherits along a family. Upward always; downward
//! only inside a user GUI `.app`. The brand allowlist is not the mechanism.

use std::collections::HashSet;

use apollo_engine::engine::protection_lineage::{
    freeze_forbidden_pids, is_foreground_family, LineageSample,
};
use apollo_engine::engine::safety::freeze_is_permitted;

/// Darwin PID_MAX is 99999. Fixtures live above it so they cannot alias loginwindow.
const BASE: u32 = 100_000;

fn sample(pid: u32, ppid: u32, name: &str, path: Option<&str>) -> LineageSample {
    LineageSample {
        pid,
        ppid,
        name: name.to_string(),
        path: path.map(str::to_string),
    }
}

fn gui(root_name: &str, helper_name: &str, bundle: &str, n: u32) -> Vec<LineageSample> {
    let root_pid = BASE + n * 10;
    let helper_pid = root_pid + 1;
    vec![
        sample(
            root_pid,
            1,
            root_name,
            Some(&format!("{bundle}/Contents/MacOS/{root_name}")),
        ),
        sample(
            helper_pid,
            root_pid,
            helper_name,
            Some(&format!(
                "{bundle}/Contents/Frameworks/{helper_name}.app/Contents/MacOS/{helper_name}"
            )),
        ),
    ]
}

#[test]
fn family_matrix_root_and_helper_share_freeze_ban() {
    let families = [
        ("Helium", "Helium Helper", "/Applications/Helium.app"),
        ("Arc", "Arc Helper", "/Applications/Arc.app"),
        ("Vivaldi", "Vivaldi Helper", "/Applications/Vivaldi.app"),
        ("Opera", "Opera Helper", "/Applications/Opera.app"),
        (
            "Microsoft Edge",
            "Microsoft Edge Helper",
            "/Applications/Microsoft Edge.app",
        ),
        (
            "Code",
            "Code Helper",
            "/Applications/Visual Studio Code.app",
        ),
        ("Brave", "Brave Helper", "/Applications/Brave Browser.app"),
        ("Discord", "Discord Helper", "/Applications/Discord.app"),
        ("Slack", "Slack Helper", "/Applications/Slack.app"),
        ("Spotify", "Spotify Helper", "/Applications/Spotify.app"),
    ];
    let mut table = Vec::new();
    for (i, (root, helper, bundle)) in families.iter().enumerate() {
        table.extend(gui(root, helper, bundle, i as u32));
    }
    let forbidden = freeze_forbidden_pids(&table, &[]);
    let mut mismatches = Vec::new();
    for (i, (root, helper, _)) in families.iter().enumerate() {
        let root_pid = BASE + (i as u32) * 10;
        let helper_pid = root_pid + 1;
        let root_ban = forbidden.contains(&root_pid);
        let helper_ban = forbidden.contains(&helper_pid);
        if root_ban != helper_ban {
            mismatches.push(format!(
                "{root}/{helper}: root={root_ban} helper={helper_ban}"
            ));
        }
        if !root_ban || !helper_ban {
            mismatches.push(format!("{root}/{helper} expected both freeze-forbidden"));
        }
    }
    assert!(
        mismatches.is_empty(),
        "family freeze protection diverged:\n  {}",
        mismatches.join("\n  ")
    );
}

#[test]
fn lineage_is_monotonic() {
    let mut table = gui("Helium", "Helium Helper", "/Applications/Helium.app", 0);
    table.push(sample(BASE + 50, 1, "rss-hog", None));
    let policy = Vec::<String>::new();
    let base: HashSet<u32> = table
        .iter()
        .filter(|s| freeze_is_permitted(&s.name, &policy, None).is_err())
        .map(|s| s.pid)
        .collect();
    let after = freeze_forbidden_pids(&table, &policy);
    assert!(
        base.is_subset(&after),
        "lineage removed protection: base={base:?} after={after:?}"
    );
    assert!(after.contains(&(BASE + 1)), "helper stays protected");
    assert!(
        after.contains(&BASE),
        "Helium root must inherit from its helper"
    );
    assert!(
        !after.contains(&(BASE + 50)),
        "an unrelated process must not inherit Helium's protection"
    );
}

#[test]
fn launchd_tree_does_not_fan_protection_downward() {
    // coreaudiod is hard-protected. Its sibling under launchd must stay freezable.
    let table = vec![
        sample(1, 0, "launchd", Some("/sbin/launchd")),
        sample(BASE + 3, 1, "coreaudiod", Some("/usr/sbin/coreaudiod")),
        sample(BASE + 4, 1, "rss-hog", Some("/usr/local/bin/rss-hog")),
    ];
    let forbidden = freeze_forbidden_pids(&table, &[]);
    assert!(
        forbidden.contains(&(BASE + 3)),
        "coreaudiod is protected by name"
    );
    assert!(
        forbidden.contains(&1),
        "upward inheritance marks launchd when a child is protected"
    );
    assert!(
        !forbidden.contains(&(BASE + 4)),
        "downward inheritance must not run on the launchd tree"
    );
}

#[test]
fn foreground_family_follows_bundle_prefix() {
    let table = gui("Helium", "Helium Helper", "/Applications/Helium.app", 0);
    let root = BASE;
    let helper = BASE + 1;
    assert!(is_foreground_family(helper, Some(root), &table));
    assert!(is_foreground_family(root, Some(root), &table));
    assert!(!is_foreground_family(helper, Some(BASE + 99), &table));
    assert!(!is_foreground_family(helper, None, &table));
}

#[test]
fn learned_policy_patterns_seed_lineage() {
    let table = vec![
        sample(
            BASE,
            1,
            "claude",
            Some("/Applications/Claude.app/Contents/MacOS/claude"),
        ),
        sample(
            BASE + 1,
            BASE,
            "claude-worker",
            Some("/Applications/Claude.app/Contents/MacOS/claude-worker"),
        ),
    ];
    let without = freeze_forbidden_pids(&table, &[]);
    assert!(
        !without.contains(&BASE) && !without.contains(&(BASE + 1)),
        "claude is not hard-protected; empty policy must not ban the family"
    );
    let with = freeze_forbidden_pids(&table, &["claude".to_string()]);
    assert!(
        with.contains(&BASE) && with.contains(&(BASE + 1)),
        "policy seed must mark the app root and its bundle child freeze-forbidden"
    );
}

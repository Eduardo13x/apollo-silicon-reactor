//! `is_boost_forbidden` documents itself as "Single source of truth for the
//! BOOST veto". F3 added `acceleration_permitted` as a second oracle and the
//! two disagree, because `is_boost_forbidden` matches hard-protected names by
//! substring while `InterventionPolicy::for_name` matches them exactly.
//!
//! Measured on this host 2026-09-05, 554 distinct process names: 27 names the
//! reflex broker used to treat as protected boost targets became accelerable
//! the moment `reflex_boost_safety` switched oracles. They are the ones whose
//! runtime name is a superstring of the hard pattern:
//!
//! ```text
//! com.apple.DriverKit-AppleBCMWLAN   hard_contains=true  class=Normal
//! BTLEServerAgent                    hard_contains=true  class=Normal
//! logd_helper                        hard_contains=true  class=Normal
//! ```
//!
//! The two oracles are allowed to disagree in exactly one direction and on
//! exactly one set: the display carve-out, which is the point of F3.

use apollo_engine::engine::safety::{
    acceleration_permitted, display_pipeline_boost_targets, is_boost_forbidden,
};

/// Runtime names seen on this host whose hard-protected pattern is a strict
/// substring. These are the names the exact-match path releases.
const SUPERSTRING_OF_A_HARD_PATTERN: &[&str] = &[
    "com.apple.DriverKit-AppleBCMWLAN",
    "BTLEServerAgent",
    "DockHelper",
    "logd_helper",
    "securityd_system",
    "mDNSResponderHelper",
    "spindump_agent",
    "trustdFileHelper",
];

#[test]
fn the_boost_veto_has_one_answer_outside_the_display_carveout() {
    let carveout: Vec<&str> = std::iter::once("WindowServer")
        .chain(display_pipeline_boost_targets().iter().copied())
        .collect();

    let mut disagreements = Vec::new();
    for name in SUPERSTRING_OF_A_HARD_PATTERN {
        if carveout.contains(name) {
            continue;
        }
        if is_boost_forbidden(name) && acceleration_permitted(name) {
            disagreements.push(*name);
        }
    }
    assert!(
        disagreements.is_empty(),
        "is_boost_forbidden vetoes these and acceleration_permitted releases them: {disagreements:?}"
    );
}

/// The carve-out must survive the fix: F3 exists so a process can be
/// unfreezable and still accelerable.
#[test]
fn the_display_carveout_still_disagrees_on_purpose() {
    for name in
        std::iter::once("WindowServer").chain(display_pipeline_boost_targets().iter().copied())
    {
        assert!(
            acceleration_permitted(name),
            "{name} is the reason F3 exists and must stay accelerable"
        );
    }
    assert!(!acceleration_permitted("kernel_task"));
    assert!(!acceleration_permitted("launchd"));
    assert!(
        !acceleration_permitted("Brave"),
        "the Chromium boost veto must survive"
    );
}

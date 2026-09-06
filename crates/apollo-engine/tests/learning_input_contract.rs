//! What Apollo is allowed to learn from.
//!
//! Read out of `/var/lib/apollo/learned_state.json` on 2026-09-06, the whole
//! experience memory — the store behind the Bayesian weights, the HRPO groups
//! and the co-occurrence graph — was 131 records:
//!
//! ```text
//!   128  Helium Helper (Renderer)
//!     1  aapt2
//!     2  apollo_engine-<16 hex>      <- cargo test binaries
//! ```
//!
//! One process, plus two of a developer's own test runs. 8 of 247 world models
//! were trusted, and this is why: it is not that the models fail to mature, it
//! is that only one of them has seen anything.
//!
//! Two things follow, and this file pins both.

use apollo_engine::engine::learning_pipeline::ActionKind;
use apollo_engine::engine::outcome_tracker::is_ephemeral_build_artifact;

/// A `cargo test` binary lives for seconds, is named for a content hash, and
/// will never be seen again. Recording an outcome against it teaches the model
/// a pattern that cannot recur.
#[test]
fn cargo_test_binaries_are_not_training_data() {
    for name in [
        "apollo_engine-ef2b7a8cb4946a25",
        "apollo_engine-66bbfb58fb8447b1",
        "protection_contract-d5843b05a9294572",
        "apollo_optimizerd-a1a99adeb34b2e74",
    ] {
        assert!(
            is_ephemeral_build_artifact(name),
            "{name} is a cargo test binary and must not enter experience memory"
        );
    }
}

/// The filter has to be narrow. A real process that merely contains a dash and
/// some hex is not a build artifact, and excluding it would blind the learner
/// to a live workload.
#[test]
fn real_processes_are_not_mistaken_for_build_artifacts() {
    for name in [
        "Helium Helper (Renderer)",
        "com.apple.WebKit.WebContent",
        "apollo-optimizerd",
        "apollo-web-bridge",
        "node",
        "rust-analyzer",
        "language_server_macos_arm",
        "IOUserBluetoothSerialDriver",
        // Short hex-ish suffixes are common in real names; only the full
        // 16-character cargo hash counts.
        "Karabiner-DriverKit-VirtualHIDDevice",
        "cmio-abcdef",
    ] {
        assert!(
            !is_ephemeral_build_artifact(name),
            "{name} is a real process and must stay learnable"
        );
    }
}

/// The one actuator that works is the one the learner never saw.
///
/// Three weeks of journal: 460 boosts, every one a confirmed mutation, against
/// 1535 throttles that mutated nothing and 22 freezes. `ActionKind` carried
/// only the three that barely happen, so `outcome_action_from_root_action`
/// returned `None` for every boost and the learner was starved by its own
/// taxonomy.
#[test]
fn the_taxonomy_covers_the_action_apollo_actually_takes() {
    let kinds = [
        ActionKind::Throttle,
        ActionKind::Freeze,
        ActionKind::Memorystatus,
        ActionKind::Boost,
    ];
    let codes: Vec<u8> = kinds.iter().map(|k| k.code()).collect();
    let mut sorted = codes.clone();
    sorted.sort_unstable();
    sorted.dedup();
    assert_eq!(
        sorted.len(),
        codes.len(),
        "every ActionKind needs its own code; a collision merges two \
         populations into one statistic"
    );
}

/// Old state must still load. The variant is additive and serialises as text,
/// so a record written before this commit reads back unchanged.
#[test]
fn records_written_before_the_boost_variant_still_load() {
    let legacy = r#"{"action_type":"memorystatus","effective":true,
        "pressure_at_action":0.51,"pressure_drop":0.28,
        "process_name":"Helium Helper (Renderer)","workload":0}"#;
    let rec: apollo_engine::engine::outcome_tracker::ExperienceRecord =
        serde_json::from_str(legacy).expect("legacy experience records still parse");
    assert_eq!(rec.action_type, Some(ActionKind::Memorystatus));
    assert!(rec.effective);
}

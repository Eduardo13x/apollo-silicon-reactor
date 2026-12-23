#[test]
fn production_captures_context_per_observation_instead_of_relabeling_history() {
    let source = include_str!("../../../src/bin/apollo-optimizerd/main.rs");
    assert!(
        !source.contains("perceptual_last_contention"),
        "one default context cannot describe historical experience"
    );
    assert!(
        source
            .matches("perceptual_experience.record_at_receipt(")
            .count()
            >= 2,
        "both the native and instrumented paths must attach their available context at receipt"
    );
}

#[test]
fn native_windows_are_reset_on_pause_sleep_and_capture_scope_changes() {
    let source = include_str!("../../../src/bin/apollo-optimizerd/main.rs");
    assert!(
        source.matches("macos_adapter.reset_window()").count() >= 3,
        "clearing joined evidence alone still leaves pre-boundary native samples in flight"
    );
}

#[test]
fn short_sleep_and_pause_publish_the_invalidation_before_waiting() {
    let source = include_str!("../../../src/bin/apollo-optimizerd/main.rs");
    let wake = source
        .split_once("if wake_just_detected {")
        .unwrap()
        .1
        .split_once("if sleep_notifier.is_sleeping()")
        .unwrap()
        .0;
    assert!(
        wake.contains("perceptual_experience.clear()")
            && wake.contains("macos_adapter.reset_window()"),
        "a sleep/wake can occur entirely between sampling cycles"
    );
    let pause = source
        .split_once("if !dry_run && Path::new(kill_switch_path()).exists() {")
        .unwrap()
        .1
        .split_once("continue;")
        .unwrap()
        .0;
    assert!(
        pause.contains("perceptual_experience_tick::publish_metrics"),
        "paused status must not publish old experience support"
    );
    assert!(
        source
            .matches("perceptual_experience.refuse_missing_context()")
            .count()
            >= 2,
        "missing context must be visible for both producers"
    );
}

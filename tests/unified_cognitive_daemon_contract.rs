//! Production ownership guard: a completed cognitive frame cannot be
//! retroactively enlarged by late daemon actions.

#[test]
fn daemon_routes_late_adaptive_actions_back_through_the_unified_planner() {
    let source = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/src/bin/apollo-optimizerd/main.rs"
    ))
    .expect("daemon source");

    assert!(source.contains("into_planning_inputs"));
    assert!(source.contains("cognitive_runtime.decide"));
    assert!(!source.contains("commit_teacher_targets"));
    assert!(!source.contains("filter_to_frame(\n                        &decision.cognitive_frame"));
    assert!(source.contains("cognitive-generations"));
    assert!(source.contains("store.stage(prepared_bundle.clone())"));
    assert!(source.contains("complete cognitive generation is not staged"));
    assert!(source.contains("RollbackReason::Invariant"));
    assert!(source.contains("is_legacy_adaptive_root_action(&action)"));
    assert!(source.contains("CognitiveRequest::default()"));
    assert!(source.contains("unified cognitive state encoding failed"));
}

#[test]
fn daemon_has_no_post_core_heuristic_qos_or_io_actuator_bypass() {
    let main = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/src/bin/apollo-optimizerd/main.rs"
    ))
    .expect("daemon source");
    let metrics_reporter = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/src/bin/apollo-optimizerd/metrics_reporter.rs"
    ))
    .expect("metrics reporter source");
    let compact_main = main.split_whitespace().collect::<Vec<_>>().join(" ");

    assert!(!main.contains("metrics_reporter::apply_io_shaping("));
    assert!(!main.contains("metrics_reporter::apply_qos_routing("));
    assert!(!main.contains(".set_tier_audited(pid, tier)"));
    assert!(!metrics_reporter.contains("io_shaper.shape("));
    assert!(!metrics_reporter.contains("set_tier_audited("));
    assert!(!compact_main
        .contains("decision .cognitive_frame .actions .interaction_qos .is_proposed()"));
}

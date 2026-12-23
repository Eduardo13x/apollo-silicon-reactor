//! F4a: experience memory preserves the pressure-only `effective` observation,
//! while general host-success learning also requires that the action did not
//! materially regress fluidity/stalls.

use apollo_engine::engine::outcome_tracker::{ExperienceMemory, ExperienceRecord, OutcomeTracker};

#[test]
fn old_experience_json_defaults_damage_terms_to_zero() {
    let rec: ExperienceRecord = serde_json::from_str(
        r#"{
            "process_name": "rss-hog",
            "pressure_at_action": 0.80,
            "pressure_drop": 0.05,
            "effective": true
        }"#,
    )
    .expect("legacy records still deserialize");
    assert_eq!(rec.fluidity_delta, 0.0);
    assert_eq!(rec.stall_fraction_delta, 0.0);
    assert!(rec.effective);
}

#[test]
fn raw_effective_flag_survives_damage_without_becoming_general_host_success() {
    let mut tracker = OutcomeTracker::new();
    tracker.observe_perceptual(1.0, 0.0);
    tracker.record_throttle("rss-hog", 0.80, 0.0);
    tracker.observe_perceptual(0.40, 0.35);
    let batch = tracker.tick_with_params(0.70, 0, 0.01, 0);
    assert!(
        batch.effective_names.is_empty(),
        "pressure relief with material UX damage is not general host success"
    );
    let rec = tracker
        .experience
        .records()
        .front()
        .expect("stored episode");
    assert!(
        rec.effective,
        "pressure drop 0.10 still counts as effective"
    );
    assert!((rec.fluidity_delta - (-0.60)).abs() < 1e-9);
    assert!((rec.stall_fraction_delta - 0.35).abs() < 1e-9);
}

#[test]
fn damage_terms_gate_general_success_weights_without_rewriting_raw_effective() {
    let run = |observe_damage: bool| {
        let mut tracker = OutcomeTracker::new();
        if observe_damage {
            tracker.observe_perceptual(1.0, 0.0);
        }
        tracker.record_throttle("rss-hog", 0.80, 0.0);
        if observe_damage {
            tracker.observe_perceptual(0.10, 0.90);
        }
        let batch = tracker.tick_with_params(0.70, 0, 0.01, 0);
        (
            batch.effective_names.clone(),
            tracker.total_effective,
            tracker
                .weights
                .get("rss-hog")
                .map(|w| (w.throttle_count, w.effective_count)),
        )
    };
    assert_eq!(run(true), (Vec::<String>::new(), 0, Some((1, 0))));
    assert_eq!(
        run(false),
        (vec!["rss-hog".to_string()], 1, Some((1, 1))),
        "a clean pressure success still advances general host-success learning"
    );
}

#[test]
fn damage_terms_round_trip_without_being_read_as_decisions() {
    let rec = ExperienceRecord {
        process_name: "Helium".into(),
        pressure_at_action: 0.70,
        pressure_drop: 0.05,
        effective: true,
        action_type: Some(apollo_engine::engine::learning_pipeline::ActionKind::Throttle),
        fluidity_delta: -0.30,
        stall_fraction_delta: 0.20,
        ..Default::default()
    };
    let json = serde_json::to_string(&rec).unwrap();
    let back: ExperienceRecord = serde_json::from_str(&json).unwrap();
    assert_eq!(back.fluidity_delta, -0.30);
    assert_eq!(back.stall_fraction_delta, 0.20);
    assert!(
        back.effective,
        "a bad fluidity trade is still a pressure success"
    );
    let mut mem = ExperienceMemory::new(8);
    for _ in 0..3 {
        mem.push(back.clone());
    }
    let (drop, _) = mem
        .query_similar("Helium", 0.70)
        .expect("query still uses pressure");
    assert!((drop - 0.05).abs() < 1e-9);
}

#[test]
fn ux_regressing_pressure_drops_do_not_warm_start_the_next_throttle() {
    use apollo_engine::engine::causal_graph::CausalGraph;
    use apollo_engine::engine::learning_pipeline::ActionKind;

    let harmful = ExperienceRecord {
        process_name: "Helper".into(),
        pressure_at_action: 0.70,
        pressure_drop: 0.05,
        effective: true,
        action_type: Some(ActionKind::Throttle),
        fluidity_delta: -0.40,
        stall_fraction_delta: 0.0,
        ..Default::default()
    };
    let mut harmed = ExperienceMemory::new(8);
    for _ in 0..3 {
        harmed.push(harmful.clone());
    }
    assert!(harmed.throttle_sample_regresses_host("Helper", 0.70));
    assert!(harmed.query_similar_host_safe("Helper", 0.70).is_none());
    let harmed_prior = CausalGraph::new()
        .confidence_map_with_experience(&harmed, 0.70)
        .get("throttle:Helper")
        .copied();
    assert!(
        harmed_prior.is_some_and(|prior| prior < 0.20),
        "three host regressions stay under the causal skip, prior={harmed_prior:?}"
    );

    let clean = ExperienceRecord {
        process_name: "Helper".into(),
        pressure_at_action: 0.70,
        pressure_drop: 0.05,
        effective: true,
        action_type: Some(ActionKind::Throttle),
        ..Default::default()
    };
    let mut safe = ExperienceMemory::new(8);
    for _ in 0..3 {
        safe.push(clean.clone());
    }
    assert!(!safe.throttle_sample_regresses_host("Helper", 0.70));
    let safe_prior = CausalGraph::new()
        .confidence_map_with_experience(&safe, 0.70)
        .get("throttle:Helper")
        .copied()
        .expect("a clean pressure drop still warm-starts");
    assert!(
        safe_prior >= 0.50,
        "clean evidence keeps the warm prior, got {safe_prior}"
    );
}

#[test]
fn cluster_boost_cannot_readmit_a_host_regressing_throttle() {
    use apollo_engine::engine::causal_graph::CausalGraph;
    use apollo_engine::engine::learning_pipeline::ActionKind;
    use std::collections::HashMap;

    let harmful = ExperienceRecord {
        process_name: "Helper".into(),
        pressure_at_action: 0.70,
        pressure_drop: 0.05,
        effective: true,
        action_type: Some(ActionKind::Throttle),
        fluidity_delta: -0.40,
        ..Default::default()
    };
    let mut experience = ExperienceMemory::new(8);
    for _ in 0..3 {
        experience.push(harmful.clone());
    }
    let mut map = CausalGraph::new().confidence_map_with_experience(&experience, 0.70);
    map.insert("throttle:Safari".to_string(), 0.80);
    let graph = CausalGraph::new();
    graph.apply_cluster_boost(
        &mut map,
        &[("Safari".to_string(), "Helper".to_string(), 10)],
    );
    assert!(
        map["throttle:Helper"] > 0.20,
        "co-occurrence still rescues a plain cold score"
    );
    CausalGraph::cap_regressed_throttle_priors(&mut map, &experience, 0.70);
    assert!(
        map["throttle:Helper"] < 0.20,
        "the host regression is reapplied after the boost"
    );
    assert_eq!(map["throttle:Safari"], 0.80);

    let mut clean_map: HashMap<String, f32> = HashMap::new();
    clean_map.insert("throttle:Mail".to_string(), 0.65);
    let clean = ExperienceRecord {
        process_name: "Mail".into(),
        pressure_at_action: 0.70,
        pressure_drop: 0.05,
        effective: true,
        action_type: Some(ActionKind::Throttle),
        ..Default::default()
    };
    let mut clean_experience = ExperienceMemory::new(8);
    for _ in 0..3 {
        clean_experience.push(clean.clone());
    }
    CausalGraph::cap_regressed_throttle_priors(&mut clean_map, &clean_experience, 0.70);
    assert_eq!(clean_map["throttle:Mail"], 0.65);
}

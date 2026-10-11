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

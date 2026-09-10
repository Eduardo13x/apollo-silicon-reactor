//! Contraejemplos de la auditoría de integridad del aprendizaje (2026-09-09).
//!
//! Dos afirmaciones sobre lo que Markov puede llamar evidencia:
//!
//! 1. Un esquema anterior guardó `prewarm_trials`/`prewarm_hits` que mezclan
//!    predicciones pasivas con aceleraciones realmente aplicadas. Restaurarlo
//!    tal cual concede autoridad de actuación a evidencia que nunca actuó.
//! 2. La probabilidad de destino se calcula sobre un histórico sin decaimiento,
//!    así que un hábito viejo y numeroso sobrevive a uno reciente y sostenido.
//!
//! Rojos a propósito hasta que C3/C4 los cierren.

use apollo_engine::engine::focus_markov::{FocusMarkov, PrewarmAdmission};

fn markov_from_fixture(name: &str, body: serde_json::Value) -> FocusMarkov {
    let path = std::env::temp_dir().join(format!(
        "apollo-markov-contract-{}-{name}.json",
        std::process::id()
    ));
    std::fs::write(&path, serde_json::to_vec(&body).unwrap()).unwrap();
    FocusMarkov::new(path)
}

#[test]
fn schema_two_mixed_evidence_does_not_keep_acceleration_authority() {
    let tracker = markov_from_fixture(
        "mixed-schema",
        serde_json::json!({
            "prewarm_calibration_schema": 2, "total_transitions": 1000,
            "transitions": {"Editor": {"Terminal": {
                "count": 1000, "total_dwell_secs": 5000.0,
                "prewarm_trials": 500, "prewarm_hits": 500, "prewarm_reliability": 1.0
            }}}
        }),
    );
    assert_eq!(
        tracker.prewarm_admission("Editor", "Terminal"),
        PrewarmAdmission::Probe,
        "schema 2 mixed passive/action counters must not authorize acceleration"
    );
}

#[test]
fn recent_habit_beats_a_large_historical_prior() {
    let mut tracker = markov_from_fixture(
        "old-habit",
        serde_json::json!({
            "prewarm_calibration_schema": 2, "total_transitions": 1000,
            "transitions": {"Editor": {"Terminal": {
                "count": 1000, "total_dwell_secs": 5000.0
            }}}
        }),
    );
    tracker.observe(Some("Editor"));
    for _ in 0..48 {
        tracker.observe(Some("Browser"));
        tracker.observe(Some("Editor"));
    }
    assert_eq!(
        tracker.predict("Editor").unwrap().app_name,
        "Browser",
        "48 recent transitions should beat a historical prior capped at four observations"
    );
}

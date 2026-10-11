//! Adversarial probes: ReflexMatcher never admits, never promotes, closed menu.

use apollo_engine::engine::reflex::{ReflexActionKind, ReflexTrigger};
use apollo_engine::engine::reflex_matcher::{
    kind_on_menu, MatcherWhoCandidate, ReflexContextFingerprint, ReflexMatchInput, ReflexMatcher,
    ReflexPolicy, ReflexPolicyOrigin,
};

fn production_half(src: &str) -> &str {
    src.split("#[cfg(test)]").next().unwrap_or(src)
}

fn pressure_input() -> ReflexMatchInput<'static> {
    ReflexMatchInput::new(
        4,
        ReflexContextFingerprint {
            pressure: 0.85,
            stutter: 0.05,
            foreground: 0.0,
            qos: 0.7,
            cpu: 0.6,
            memory: 0.5,
            thermal: 0.1,
            latency: 0.7,
        },
    )
}

fn stutter_input() -> ReflexMatchInput<'static> {
    ReflexMatchInput::new(
        2,
        ReflexContextFingerprint {
            pressure: 0.1,
            stutter: 0.9,
            foreground: 0.9,
            qos: 0.2,
            cpu: 0.4,
            memory: 0.3,
            thermal: 0.0,
            latency: 0.1,
        },
    )
}

#[test]
fn reflex_matcher_cannot_name_mutation_authority_or_admit() {
    let production = production_half(include_str!("../src/engine/reflex_matcher.rs"));
    assert!(!production.contains("MutationAuthority"));
    assert!(!production.contains("promote_from_authority"));
    assert!(!production.contains("RootAction"));
    assert!(!production.contains("execute_actions"));
    assert!(!production.contains("ReflexDecision::Admit"));
    assert!(!production.contains("Jevlike"));
    assert!(!production.contains("jevlike"));
}

#[test]
fn shadow_hop_does_not_change_actuation_and_stays_on_the_menu() {
    let mut matcher = ReflexMatcher::new();
    let report = matcher.observe(pressure_input());
    assert_eq!(matcher.last_status().phase, "shadow");
    assert_ne!(report.chosen.as_str(), "nice");
    assert_ne!(report.chosen.as_str(), "markov-prewarm");
    assert_ne!(report.chosen.as_str(), "task-qos");
    if !report.chosen.is_empty() && report.chosen != "noop" {
        let kind = match report.chosen.as_str() {
            "interaction-qos" => ReflexActionKind::InteractionQos,
            "temporal-boost" => ReflexActionKind::TemporalBoost,
            other => panic!("menu leaked {other}"),
        };
        assert!(kind_on_menu(kind));
    }
}

#[test]
fn shuffle_control_fail_closes_when_context_does_not_matter() {
    let mut matcher = ReflexMatcher::new();
    let report = matcher.observe(ReflexMatchInput::new(
        1,
        ReflexContextFingerprint {
            pressure: 0.0,
            stutter: 0.0,
            foreground: 0.0,
            qos: 0.0,
            cpu: 0.0,
            memory: 0.0,
            thermal: 0.0,
            latency: 0.0,
        },
    ));
    assert!(report.fail_closed);
    assert!(report.chosen.is_empty());
    assert!(!report.would_fire);
}

#[test]
fn prepare_does_not_enter_the_live_table() {
    let mut matcher = ReflexMatcher::new();
    let report = matcher.observe(stutter_input());
    assert_eq!(report.chosen, "interaction-qos");
    matcher.prepare();
    assert_eq!(matcher.pending_kind(), Some("interaction-qos"));
    assert_eq!(matcher.policy_count(), 0);
    assert!(!matcher.observe(stutter_input()).would_fire);
}

#[test]
fn gold_cannot_install_a_live_policy() {
    let mut matcher = ReflexMatcher::new();
    matcher.observe_gold(ReflexActionKind::TemporalBoost, true, 0.9);
    assert_eq!(matcher.policy_count(), 0);
    let mut policy = ReflexPolicy::new(
        ReflexTrigger::Prediction,
        ReflexActionKind::TemporalBoost,
        ReflexPolicyOrigin::JepaPrepared,
        1_000,
    )
    .unwrap();
    policy.evidence_count = 8;
    policy.confidence = 0.7;
    matcher.install_policy(policy).unwrap();
    matcher.observe_gold(ReflexActionKind::TemporalBoost, false, 0.0);
    matcher.observe_gold(ReflexActionKind::TemporalBoost, false, 0.0);
    matcher.observe_gold(ReflexActionKind::TemporalBoost, false, 0.0);
    matcher.observe_gold(ReflexActionKind::TemporalBoost, false, 0.0);
    let report = matcher.observe(pressure_input());
    assert!(!report.would_fire);
}

#[test]
fn isolated_who_and_lane_never_admit_or_rewrite_kind() {
    let who = [
        MatcherWhoCandidate {
            label: "Alacritty".to_string(),
            pid: 11,
            foreground: true,
            build: false,
            chromium: false,
        },
        MatcherWhoCandidate {
            label: "rustc".to_string(),
            pid: 22,
            foreground: false,
            build: true,
            chromium: false,
        },
    ];
    let mut input = stutter_input();
    input.who = &who;
    let mut matcher = ReflexMatcher::new();
    let report = matcher.observe(input);
    assert_eq!(report.chosen, "interaction-qos");
    assert_eq!(report.who, "Alacritty");
    assert_eq!(report.lane, "task-qos");
    assert_ne!(report.who, "rustc");
    assert!(!report.would_fire);
    assert_eq!(matcher.last_status().phase, "shadow");
    assert!(!kind_on_menu(ReflexActionKind::Nice));
    assert!(!kind_on_menu(ReflexActionKind::InteractiveIoRelease));
}

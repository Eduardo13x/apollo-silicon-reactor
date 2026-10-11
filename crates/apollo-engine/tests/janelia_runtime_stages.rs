//! J2 — the four stages compose, and each one only sees its own vocabulary.
//!
//! The spec's §4 claim #3, split into the two halves the user asked for:
//!
//! 1. A fixed opportunity composes, through all four stages, to one specific
//!    reproducible interpretation. The pinned numbers below are readings off
//!    the measured MaleCNS graph, not chosen constants — if the adaptation
//!    scaling, the connectome asset, or the readout changes, they move.
//! 2. Changing only what the *adaptation* stage carries changes the output;
//!    changing Apollo semantics the adapter never encodes does not. That is
//!    what proves the interpretation stage cannot be silently reading Apollo's
//!    vocabulary behind the connectome's back: if it were, two opportunities
//!    that reach the circuit as the identical stimulus would still differ.

use apollo_engine::engine::action_policy::ActionContext;
use apollo_engine::engine::audit_types::DecisionReason;
use apollo_engine::engine::janelia_opportunity::JaneliaOpportunity;
use apollo_engine::engine::janelia_runtime::{
    adapt, excite, interpret, JaneliaRecommendation, JaneliaRuntime, STIMULUS_CHANNELS,
};
use apollo_engine::engine::malecns_circuit::{self, MBON_COUNT};
use apollo_engine::engine::safety::ProtectionLevel;
use apollo_engine::engine::types::RootAction;
use apollo_engine::engine::world_state::WorldIdentity;

/// Apollo-semantic fields the adaptation stage *does* carry into the circuit.
struct Adapted {
    pressure: f64,
    swap_gb: f64,
    thrashing_score: f64,
    p_oom_30s: Option<f64>,
    learned_yield: Option<f64>,
}

const BASELINE: Adapted = Adapted {
    pressure: 0.90,
    swap_gb: 2.0,
    thrashing_score: 12_500.0,
    p_oom_30s: Some(0.30),
    learned_yield: Some(0.46),
};

/// `unadapted` picks the values of every field the adapter must ignore, so the
/// two variants of a fixture differ everywhere *except* in what the connectome
/// receives.
fn context(adapted: &Adapted, unadapted: bool) -> ActionContext {
    ActionContext {
        pressure: adapted.pressure,
        swap_gb: adapted.swap_gb,
        thrashing_score: adapted.thrashing_score,
        p_oom_30s: adapted.p_oom_30s,
        learned_yield: adapted.learned_yield,
        p_jank_60s: Some(0.20),
        hot_page_fraction: Some(0.55),
        wss_mb: Some(768.0),
        imagined_margin: Some(0.15),

        // Nothing below this line is encoded into a circuit channel.
        has_sleep_assertion: unadapted,
        call_in_progress: unadapted,
        idle_secs: if unadapted { 900.0 } else { 3.0 },
        foreground_pid: if unadapted { Some(4242) } else { None },
        is_foreground_family: unadapted,
        is_recently_active: unadapted,
        thermal_emergency: unadapted,
        interrupt_phase: if unadapted { 3 } else { 0 },
        protection_level: if unadapted {
            ProtectionLevel::ConditionalForeground
        } else {
            ProtectionLevel::Unprotected
        },
        sensor_age_ms: Some(if unadapted { 9_000 } else { 10 }),
        epistemic_uncertainty: if unadapted { 0.8 } else { 0.0 },
        is_on_battery: Some(unadapted),
        wakeups_per_sec: Some(if unadapted { 4_000.0 } else { 1.0 }),
        ctx_switches_per_sec: Some(if unadapted { 90_000.0 } else { 10.0 }),
        distill_tick_scale: None,
    }
}

fn identity(revision: u64) -> WorldIdentity {
    WorldIdentity {
        daemon_epoch: 7_411,
        revision,
        workload_id: 5,
        capability_revision: 2,
        session_revision: 6,
        ..Default::default()
    }
}

fn opportunity(adapted: &Adapted, unadapted: bool) -> JaneliaOpportunity {
    // pid / name / free-text reason are Apollo vocabulary too: only the action
    // *class* is adapted, so these vary with `unadapted` as well.
    let candidate = RootAction::freeze(
        if unadapted { 31_337 } else { 42 },
        if unadapted { "other_proc" } else { "test_proc" },
        if unadapted {
            "another reason"
        } else {
            "reason"
        },
        DecisionReason::PressureContext,
    );
    JaneliaOpportunity::observe(
        &candidate,
        &context(adapted, unadapted),
        Some(identity(if unadapted { 999 } else { 93 })),
    )
    .expect("a freeze with a published identity is in scope")
}

/// The four stages are separately callable, and the runtime is exactly their
/// composition — nothing extra happens inside `evaluate`.
///
/// This is also what keeps each stage honest about its vocabulary: `excite`
/// accepts only a stimulus and `interpret` only circuit responses, so a future
/// change that wanted to smuggle an `ActionContext` past the connectome would
/// have to alter a signature here to do it.
#[test]
fn each_stage_is_callable_on_its_own_and_the_runtime_is_their_composition() {
    assert!(
        malecns_circuit::initialize(),
        "the measured asset must load for a stage-by-stage walk"
    );
    let opportunity = opportunity(&BASELINE, false);

    // Stage 2 — Apollo semantics in, raw channels out.
    let stimulus = adapt(&opportunity);
    assert_eq!(
        stimulus.channels().len(),
        STIMULUS_CHANNELS,
        "the adapter fills every channel it declares"
    );

    // Stage 3 — the real connectome, twice: the action, and its absence.
    let silenced = stimulus.without_action();
    assert_ne!(
        stimulus.channels(),
        silenced.channels(),
        "silencing the action channel must actually change the stimulus"
    );
    let response = excite(&stimulus).expect("the graph answers the full stimulus");
    let reference = excite(&silenced).expect("the graph answers the silenced stimulus");
    assert_eq!(
        response.cells().len(),
        MBON_COUNT,
        "the readout is one activation per MBON cell of the measured pathway"
    );
    assert_ne!(
        response.cells(),
        reference.cells(),
        "the measured graph must distinguish the two stimuli"
    );

    // Stage 4 — the readout, and nothing but the readout.
    assert_eq!(
        interpret(&response, &reference),
        JaneliaRuntime::new(0)
            .evaluate(&opportunity)
            .expect("the runtime reads the same graph"),
        "evaluate() must be exactly adapt -> excite -> interpret"
    );
}

/// User's claim #3, first half — the four stages compose to one specific,
/// reproducible interpretation.
#[test]
fn four_stages_compose_to_a_specific_reproducible_interpretation() {
    let opportunity = opportunity(&BASELINE, false);

    let first = JaneliaRuntime::new(0)
        .evaluate(&opportunity)
        .expect("the measured connectome is present, so the stages produce a reading");
    let second = JaneliaRuntime::new(0)
        .evaluate(&opportunity)
        .expect("a second runtime reads the same graph");

    assert_eq!(
        first, second,
        "the same opportunity through the same graph must interpret identically"
    );

    assert_eq!(
        first.recommendation(),
        JaneliaRecommendation::Intervene,
        "recommendation off the measured graph"
    );
    assert!(
        (first.confidence() - 0.25).abs() < 1e-12,
        "confidence off the measured graph, got {}",
        first.confidence()
    );
    let effect = first.expected_effect();
    assert!(
        (effect.pressure - -0.027_153_775_587_613_15).abs() < 1e-12,
        "expected pressure relief off the measured graph, got {}",
        effect.pressure
    );

    // The readout is one scalar. It is applied to one dimension and no other:
    // filling the rest would be inventing structure the circuit never produced.
    for (name, value) in [
        ("fluidity", effect.fluidity),
        ("latency", effect.latency),
        ("energy", effect.energy),
        ("cpu", effect.cpu),
        ("thermal", effect.thermal),
        ("thrashing", effect.thrashing),
        ("stall", effect.stall),
    ] {
        assert_eq!(value, 0.0, "{name} must stay untouched, got {value}");
    }
}

/// User's claim #3, second half — the interpretation stage reads the circuit
/// and nothing else.
#[test]
fn only_what_the_adapter_encodes_can_move_the_interpretation() {
    let plain = JaneliaRuntime::new(0)
        .evaluate(&opportunity(&BASELINE, false))
        .expect("baseline reading");

    // Same adapted channels, wholly different Apollo semantics around them.
    let noisy = JaneliaRuntime::new(0)
        .evaluate(&opportunity(&BASELINE, true))
        .expect("reading with every unadapted field changed");
    assert_eq!(
        plain, noisy,
        "Apollo semantics the connectome never received must not reach the \
         interpretation; a difference here means a stage read around the circuit"
    );

    // One adapted channel moved, everything else held: the output must move.
    let thrashed = JaneliaRuntime::new(0)
        .evaluate(&opportunity(
            &Adapted {
                thrashing_score: 45_000.0,
                ..BASELINE
            },
            false,
        ))
        .expect("reading with a single adapted channel moved");
    assert_ne!(
        plain, thrashed,
        "a channel the adapter does encode must change the interpretation"
    );
    assert!(
        (plain.expected_effect().pressure - thrashed.expected_effect().pressure).abs() > 1e-9,
        "the moved channel must reach the expected effect, not just the label"
    );

    // And it is the adaptation that moved it, deterministically — not noise.
    let again = JaneliaRuntime::new(0)
        .evaluate(&opportunity(
            &Adapted {
                thrashing_score: 45_000.0,
                ..BASELINE
            },
            false,
        ))
        .expect("second reading of the moved channel");
    assert_eq!(thrashed, again, "the move is deterministic");
}

/// Both recommendations are reachable from real contexts. Without this, a
/// change that collapsed the readout into one constant answer would still pass
/// every assertion above — the output would stay reproducible and still move
/// with the adapted channels, while saying nothing.
///
/// The two values below are readings, not a tuned threshold: `Hold` is the
/// identity case, where considering the action displaces none of the eight
/// winning readout cells.
#[test]
fn the_recommendation_axis_is_not_constant() {
    let mut runtime = JaneliaRuntime::new(0);
    let read = |runtime: &mut JaneliaRuntime, pressure: f64| {
        runtime
            .evaluate(&opportunity(
                &Adapted {
                    pressure,
                    ..BASELINE
                },
                false,
            ))
            .expect("reading")
            .recommendation()
    };

    assert_eq!(
        read(&mut runtime, 0.35),
        JaneliaRecommendation::Hold,
        "this context leaves the readout population untouched by the action"
    );
    assert_eq!(
        read(&mut runtime, 0.90),
        JaneliaRecommendation::Intervene,
        "this one displaces part of it"
    );
}

/// A semantic value the circuit cannot accept produces no interpretation at
/// all. Nothing downstream is handed a defaulted or clamped reading.
#[test]
fn a_non_finite_semantic_value_fails_closed() {
    let broken = opportunity(
        &Adapted {
            pressure: f64::NAN,
            ..BASELINE
        },
        false,
    );
    assert!(
        JaneliaRuntime::new(0).evaluate(&broken).is_none(),
        "a non-finite channel must yield no interpretation"
    );
}

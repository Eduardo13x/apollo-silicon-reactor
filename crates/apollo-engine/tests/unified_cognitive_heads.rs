use apollo_engine::engine::action_accumulator::{ActionPhase, EmitContext};
use apollo_engine::engine::audit_types::DecisionReason;
use apollo_engine::engine::capability_graph::CapabilityGraph;
use apollo_engine::engine::cognitive_contract::{
    AccumulatedAction, ActionBatch, ActionNomination, BoundedProbability, CognitiveProcessTarget,
    EvidenceOrigin, ExpectedOutcome, ExpertId, IntentRationale, NominationSource, OutcomeDirection,
    PrewarmIntent, ProcessIntent, SignalFamily, UnifiedIntent,
};
use apollo_engine::engine::cognitive_model::{CognitiveCore, MaterializationDisposition};
use apollo_engine::engine::rsi::GenerationId;
use apollo_engine::engine::telemetry_medallion::{ActuatorObjective, EvidenceTier};
use apollo_engine::engine::types::RootAction;
use apollo_engine::engine::unified_cognitive_heads::{
    DecisionRoute, FactorPolarity, HeadFactors, PlanAbstentionReason, PlanOutcome, PlanRejection,
    PlanningTerminalReason, TeacherSignal, UnifiedHeads, WithholdReason, MAX_ACTION_NOMINATIONS,
};
use apollo_engine::engine::unified_cognitive_state::{
    RegionInput, UnifiedState, UnifiedStateInputs,
};
use apollo_engine::engine::world_state::{FeatureStore, WorldIdentity, WorldStateSnapshot};

fn state() -> UnifiedState {
    state_with_scheduling(RegionInput::fresh(vec![0.8]))
}

fn state_with_scheduling(scheduling: RegionInput) -> UnifiedState {
    let snapshot = WorldStateSnapshot::new(
        WorldIdentity {
            daemon_epoch: 1,
            revision: 2,
            workload_id: 3,
            capability_revision: 4,
            thermal_revision: 5,
            process_revision: 6,
            session_revision: 7,
            kill_switch: false,
            sleeping: false,
        },
        8,
        FeatureStore::try_new(1, vec![0.2]).unwrap(),
    )
    .unwrap();
    let capabilities = CapabilityGraph::try_new(4, "test", vec![]).unwrap();
    UnifiedState::encode(
        &snapshot,
        &capabilities,
        UnifiedStateInputs {
            generation: GenerationId(9),
            workload: RegionInput::fresh(vec![0.8]),
            memory: RegionInput::fresh(vec![0.8]),
            scheduling,
            visual: RegionInput::fresh(vec![0.8]),
            io_network: RegionInput::fresh(vec![0.8]),
            media: RegionInput::fresh(vec![0.8]),
            energy_thermal: RegionInput::fresh(vec![0.1]),
            survival: RegionInput::fresh(vec![0.1]),
            temporal_causal: RegionInput::fresh(vec![0.1]),
            ..UnifiedStateInputs::default()
        },
    )
    .unwrap()
}

fn systemic_state(
    demand: f32,
    self_cost: f32,
    emerging_risk: f32,
    thermal_cost: f32,
) -> UnifiedState {
    systemic_state_with_gpu(demand, self_cost, emerging_risk, Some(thermal_cost), None)
}

fn systemic_state_with_gpu(
    demand: f32,
    self_cost: f32,
    emerging_risk: f32,
    thermal: Option<f32>,
    gpu: Option<f32>,
) -> UnifiedState {
    let snapshot = WorldStateSnapshot::new(
        WorldIdentity {
            daemon_epoch: 1,
            revision: 2,
            workload_id: 3,
            capability_revision: 4,
            thermal_revision: 5,
            process_revision: 6,
            session_revision: 7,
            kill_switch: false,
            sleeping: false,
        },
        8,
        FeatureStore::try_new(1, vec![0.2]).unwrap(),
    )
    .unwrap();
    let capabilities = CapabilityGraph::try_new(4, "test", vec![]).unwrap();
    UnifiedState::encode(
        &snapshot,
        &capabilities,
        UnifiedStateInputs {
            generation: GenerationId(9),
            workload: RegionInput::fresh(vec![demand]),
            memory: RegionInput::fresh(vec![demand]),
            scheduling: RegionInput::fresh(vec![demand]),
            visual: RegionInput::fresh(vec![demand]),
            io_network: RegionInput::fresh(vec![demand]),
            media: RegionInput::fresh(vec![demand]),
            energy_thermal: RegionInput::fresh(thermal.into_iter().chain(gpu).collect()),
            thermal_pressure: thermal,
            survival: RegionInput::fresh(vec![emerging_risk]),
            temporal_causal: RegionInput::fresh(vec![emerging_risk]),
            self_performance: RegionInput::fresh(vec![self_cost]),
            ..UnifiedStateInputs::default()
        },
    )
    .unwrap()
}

fn origin(group: u64, producer: ExpertId) -> EvidenceOrigin {
    EvidenceOrigin::try_new(11, SignalFamily::Causal, producer, group).unwrap()
}

fn boost(state: &UnifiedState, pid: u32, name: &str) -> ActionNomination {
    ActionNomination::try_new(
        state.identity,
        NominationSource::NativeTargeting,
        origin(100 + pid as u64, ExpertId::Native),
        UnifiedIntent::ProcessBoost(ProcessIntent {
            target: CognitiveProcessTarget::try_new(pid, name.to_string(), 10, 0).unwrap(),
            rationale: IntentRationale {
                reason: "interactive".to_string(),
                decision_reason: DecisionReason::InteractiveFocus,
            },
        }),
        ExpectedOutcome {
            objective: ActuatorObjective::Responsiveness,
            direction: OutcomeDirection::Improve,
            horizon_cycles: 2,
        },
        BoundedProbability::try_new(0.1).unwrap(),
        EvidenceTier::Bronze,
    )
    .unwrap()
}

fn freeze_action(pid: u32) -> RootAction {
    RootAction::FreezeProcess {
        pid,
        name: format!("Leaker{pid}"),
        reason: "memory-leak recovery".to_string(),
        decision_reason: DecisionReason::PressureContext,
        start_sec: 10,
        start_usec: 0,
    }
}

fn freeze(state: &UnifiedState, pid: u32, name: &str) -> ActionNomination {
    ActionNomination::try_new(
        state.identity,
        NominationSource::NativeTargeting,
        origin(200 + pid as u64, ExpertId::Native),
        UnifiedIntent::ProcessFreeze(ProcessIntent {
            target: CognitiveProcessTarget::try_new(pid, name.to_string(), 10, 0).unwrap(),
            rationale: IntentRationale {
                reason: "crisis".to_string(),
                decision_reason: DecisionReason::PressureContext,
            },
        }),
        ExpectedOutcome {
            objective: ActuatorObjective::Recovery,
            direction: OutcomeDirection::Recover,
            horizon_cycles: 2,
        },
        BoundedProbability::try_new(0.1).unwrap(),
        EvidenceTier::Bronze,
    )
    .unwrap()
}

#[test]
fn measured_leak_probability_reaches_the_unchanged_floor() {
    let state = state();
    let scored = ActionBatch {
        entries: vec![AccumulatedAction::Mechanical {
            action: freeze_action(41),
            context: EmitContext::new(ActionPhase::Survival, "test", "memory_leak_recovery")
                .with_producer_probability(0.80),
        }],
    }
    .into_planning_inputs(state.identity, 12);
    assert_eq!(scored.nominations.len(), 1);
    assert!((scored.nominations[0].probability.get() - 0.80).abs() < 1.0e-4);
    assert!((scored.nominations[0].uncertainty.get() - 0.20).abs() < 1.0e-4);
    let planned = UnifiedHeads::new().plan(&state, HeadFactors::empty(), scored.nominations);
    assert_eq!(planned.decisions.len(), 1);
    assert!(planned.decisions[0].withhold.is_none());

    let boundary = ActionBatch {
        entries: vec![AccumulatedAction::Mechanical {
            action: freeze_action(42),
            context: EmitContext::new(ActionPhase::Survival, "test", "memory_leak_recovery")
                .with_producer_probability(0.75),
        }],
    }
    .into_planning_inputs(state.identity, 12);
    let at_floor = UnifiedHeads::new().plan(&state, HeadFactors::empty(), boundary.nominations);
    assert_eq!(at_floor.decisions.len(), 1);

    let short = ActionBatch {
        entries: vec![AccumulatedAction::Mechanical {
            action: freeze_action(43),
            context: EmitContext::new(ActionPhase::Survival, "test", "memory_leak_recovery")
                .with_producer_probability(0.74),
        }],
    }
    .into_planning_inputs(state.identity, 12);
    let below = UnifiedHeads::new().plan(&state, HeadFactors::empty(), short.nominations);
    assert!(below.decisions.is_empty());
    assert_eq!(
        below.recommendations[0].withhold,
        Some(WithholdReason::BelowApplyFloor)
    );

    let unscored = ActionBatch {
        entries: vec![AccumulatedAction::Mechanical {
            action: freeze_action(44),
            context: EmitContext::new(ActionPhase::Survival, "test", "memory_leak_recovery"),
        }],
    }
    .into_planning_inputs(state.identity, 12);
    assert!((unscored.nominations[0].probability.get() - 0.70).abs() < 1.0e-4);
    let legacy = UnifiedHeads::new().plan(&state, HeadFactors::empty(), unscored.nominations);
    assert!(legacy.decisions.is_empty());
    assert_eq!(legacy.floor_gap.producer, 1);
    assert_eq!(legacy.floor_gap.score_70, 1);

    assert!(
        EmitContext::new(ActionPhase::Survival, "test", "memory_leak_recovery")
            .with_producer_probability(f32::NAN)
            .producer_probability
            .is_none()
    );
    assert!(
        EmitContext::new(ActionPhase::Survival, "test", "memory_leak_recovery")
            .with_producer_probability(1.5)
            .producer_probability
            .is_none()
    );
}

#[test]
fn correlated_teachers_cannot_outvote_one_independent_negative() {
    let state = state();
    let factors = HeadFactors::try_new(vec![
        TeacherSignal::new(
            origin(1, ExpertId::WorldModel),
            0.95,
            FactorPolarity::Support,
        )
        .unwrap(),
        TeacherSignal::new(origin(1, ExpertId::Jepa), 0.95, FactorPolarity::Support).unwrap(),
        TeacherSignal::new(origin(2, ExpertId::Causal), 0.95, FactorPolarity::Veto).unwrap(),
    ])
    .unwrap();

    let plan = UnifiedHeads::new().plan(&state, factors, vec![boost(&state, 12, "Editor")]);
    assert!(plan.decisions.is_empty());
    assert_eq!(plan.support.len(), 2);
    assert!(plan.rejections.contains(&PlanRejection::DecisiveVeto));
}

#[test]
fn decisive_veto_accounts_for_every_nomination_as_a_terminal() {
    let state = state();
    let factors = HeadFactors::try_new(vec![TeacherSignal::new(
        origin(2, ExpertId::Causal),
        0.95,
        FactorPolarity::Veto,
    )
    .unwrap()])
    .unwrap();
    let nominations = vec![boost(&state, 12, "Editor"), boost(&state, 13, "Browser")];

    let plan = UnifiedHeads::new().plan(&state, factors, nominations);

    assert!(plan.terminals_account_for(2));
    assert_eq!(plan.terminal_records.len(), 2);
    assert_eq!(plan.terminal_records[0].proposal_id.sequence, 0);
    assert_eq!(plan.terminal_records[1].proposal_id.sequence, 1);
    assert!(plan
        .terminal_records
        .iter()
        .all(|terminal| terminal.reason == PlanningTerminalReason::DecisiveVeto));
}

#[test]
fn planning_trace_is_bounded_and_excludes_process_details() {
    let current = state();
    let private_name = "PrivateWindowName";
    let nominations = vec![boost(&current, 501, private_name)];
    let plan = UnifiedHeads::new().plan(&current, HeadFactors::empty(), nominations);

    assert!(plan.terminals_account_for(1));
    assert_eq!(plan.terminal_records.len(), 1);
    assert_eq!(
        plan.terminal_records[0].proposal_id.identity,
        current.identity
    );

    let encoded = serde_json::to_string(&plan.terminal_records).unwrap();
    assert!(!encoded.contains(private_name));
    assert!(!encoded.contains("\"pid\""));
    assert!(!encoded.contains("\"path\""));
}

#[test]
fn nomination_overflow_accounts_for_each_unprocessed_candidate() {
    let state = state();
    let nominations = (0..=MAX_ACTION_NOMINATIONS)
        .map(|index| boost(&state, (index + 1) as u32, &format!("Process-{index:03}")))
        .collect::<Vec<_>>();
    let total = nominations.len();

    let plan = UnifiedHeads::new().plan(&state, HeadFactors::empty(), nominations);

    assert!(plan.terminals_account_for(total));
    assert_eq!(plan.terminal_records.len(), MAX_ACTION_NOMINATIONS);
    assert_eq!(
        plan.terminal_overflow.as_ref().map(|range| range.count),
        Some(1)
    );
    assert_eq!(
        plan.terminal_overflow.as_ref().map(|range| range.reason),
        Some(PlanningTerminalReason::InputCapacity)
    );
}

#[test]
fn no_teacher_evidence_does_not_block_a_safe_native_nomination() {
    let state = state();
    let plan = CognitiveCore::plan_unified(
        &state,
        HeadFactors::empty(),
        vec![boost(&state, 12, "Editor")],
    );

    assert!(matches!(
        plan.decisions.first().map(|decision| &decision.intent),
        Some(UnifiedIntent::ProcessBoost(_))
    ));
    assert!(matches!(
        CognitiveCore::materialize_unified(&plan).as_slice(),
        [apollo_engine::engine::types::RootAction::BoostProcess { .. }]
    ));
    let decision = &plan.decisions[0];
    assert_eq!(decision.route, DecisionRoute::Apply);
    assert!(decision.probability.get() >= 0.60);
    assert!(decision.confidence.get() >= 0.60);
    assert_eq!(decision.uncertainty.get(), 0.1);
    assert!(decision
        .support
        .origins()
        .iter()
        .any(|origin| origin.correlation_group == 112));
}

#[test]
fn low_system_demand_demotes_apply_without_erasing_the_recommendation() {
    let state = systemic_state(0.10, 0.10, 0.10, 0.10);
    let plan = CognitiveCore::plan_unified(
        &state,
        HeadFactors::empty(),
        vec![boost(&state, 12, "Editor")],
    );

    assert!(plan.decisions.is_empty());
    assert_eq!(plan.recommendations.len(), 1);
    assert_eq!(
        plan.recommendations[0].floor_binding,
        Some(apollo_engine::engine::unified_cognitive_heads::FloorBinding::SystemicContextCap)
    );
    assert_eq!(plan.floor_gap.systemic, 1);
    assert!(plan.terminal_records.iter().any(|terminal| {
        terminal.reason == PlanningTerminalReason::RecommendationSystemicFloor
    }));
    assert!(plan.recommendations[0].probability.get() >= 0.50);
    assert!(plan.recommendations[0].probability.get() < 0.60);
}

#[test]
fn high_apollo_self_cost_demotes_optional_work_but_not_survival_work() {
    let state = systemic_state(0.80, 0.90, 0.10, 0.10);

    let optional = CognitiveCore::plan_unified(
        &state,
        HeadFactors::empty(),
        vec![boost(&state, 12, "Editor")],
    );
    assert!(optional.decisions.is_empty());
    assert_eq!(optional.recommendations.len(), 1);
    assert_eq!(optional.floor_gap.systemic, 1);

    let survival = UnifiedHeads::new().plan_with_authority(
        &state,
        HeadFactors::empty(),
        vec![freeze(&state, 13, "Leaker")],
        BoundedProbability::try_new(0.95).unwrap(),
    );
    assert_eq!(survival.decisions.len(), 1);
    assert_eq!(survival.floor_gap.systemic, 0);
}

#[test]
fn emerging_survival_risk_disables_low_demand_demotion() {
    let state = systemic_state(0.10, 0.10, 0.60, 0.10);
    let plan = CognitiveCore::plan_unified(
        &state,
        HeadFactors::empty(),
        vec![boost(&state, 12, "Editor")],
    );

    assert_eq!(plan.decisions.len(), 1);
    assert!(plan.recommendations.is_empty());
    assert_eq!(plan.floor_gap.systemic, 0);
}

#[test]
fn high_thermal_cost_demotes_optional_performance_work() {
    let state = systemic_state(0.80, 0.10, 0.10, 0.90);
    let plan = CognitiveCore::plan_unified(
        &state,
        HeadFactors::empty(),
        vec![boost(&state, 12, "Editor")],
    );

    assert!(plan.decisions.is_empty());
    assert_eq!(plan.recommendations.len(), 1);
    assert_eq!(plan.floor_gap.systemic, 1);
}

#[test]
fn busy_gpu_is_not_thermal_stress_or_a_reason_to_demote_responsiveness() {
    for thermal in [Some(0.0), None] {
        let state = systemic_state_with_gpu(0.80, 0.10, 0.10, thermal, Some(0.95));
        let plan = CognitiveCore::plan_unified(
            &state,
            HeadFactors::empty(),
            vec![boost(&state, 12, "Editor")],
        );
        assert_eq!(plan.decisions.len(), 1, "thermal={thermal:?}");
        assert_eq!(plan.floor_gap.systemic, 0);
    }
}

#[test]
fn systemic_context_never_boosts_a_nomination_above_its_estimate() {
    let state = state();
    let nomination = boost(&state, 12, "Editor");
    let original_probability = nomination.probability.get();
    let original_confidence = nomination.confidence.get();
    let plan = CognitiveCore::plan_unified(&state, HeadFactors::empty(), vec![nomination]);
    let decision = plan.decisions.first().expect("apply under real demand");

    assert!(decision.probability.get() <= original_probability);
    assert!(decision.confidence.get() <= original_confidence);
}

#[test]
fn producer_probability_caps_the_planner_instead_of_being_inflated_by_authority() {
    let state = state();
    let mut nomination = boost(&state, 12, "Editor");
    nomination.probability = BoundedProbability::try_new(0.55).unwrap();
    nomination.confidence = BoundedProbability::try_new(0.95).unwrap();

    let plan = UnifiedHeads::new().plan_with_authority(
        &state,
        HeadFactors::empty(),
        vec![nomination],
        BoundedProbability::try_new(0.95).unwrap(),
    );

    assert!(plan.decisions.is_empty());
    assert_eq!(plan.recommendations.len(), 1);
    assert_eq!(plan.recommendations[0].probability.get(), 0.55);
}

#[test]
fn a_floor_miss_dropped_from_the_recommendation_list_keeps_the_floor_reason() {
    let state = state();
    let nominations = (1..=3)
        .map(|pid| {
            let mut nomination = boost(&state, pid, &format!("Editor{pid}"));
            nomination.probability = BoundedProbability::try_new(0.55).unwrap();
            nomination
        })
        .collect();

    let plan = UnifiedHeads::new().plan(&state, HeadFactors::empty(), nominations);

    assert!(plan.decisions.is_empty());
    assert_eq!(plan.recommendations.len(), 2);
    assert_eq!(
        plan.terminal_records
            .iter()
            .filter(|terminal| {
                terminal.reason == PlanningTerminalReason::RecommendationCalibrationFloor
            })
            .count(),
        3
    );
    assert!(plan.terminal_records.iter().all(|terminal| {
        terminal.reason != PlanningTerminalReason::RecommendationBelowFloor
            && terminal.reason != PlanningTerminalReason::RecommendationCapacity
    }));
    assert_eq!(plan.floor_gap.calibration, 3);
    assert_eq!(plan.floor_gap.producer, 0);
    let floor_stops = plan.floor_gap.producer
        + plan.floor_gap.uncertainty
        + plan.floor_gap.authority
        + plan.floor_gap.calibration;
    assert_eq!(floor_stops, 3);
    assert_eq!(
        CognitiveCore::materialize_unified_report(&plan)
            .bridge_resolution()
            .attempted,
        0
    );
}

#[test]
fn planner_ranks_best_calibrated_actions_before_semantic_tiebreaks() {
    let state = state();
    let mut low = boost(&state, 30, "Alpha");
    low.probability = BoundedProbability::try_new(0.65).unwrap();
    let mut best = boost(&state, 20, "Zulu");
    best.probability = BoundedProbability::try_new(0.90).unwrap();
    let mut middle = boost(&state, 10, "Beta");
    middle.probability = BoundedProbability::try_new(0.75).unwrap();

    let plan = UnifiedHeads::new().plan(&state, HeadFactors::empty(), vec![low, best, middle]);

    assert_eq!(plan.decisions.len(), 2);
    let names: Vec<_> = plan
        .decisions
        .iter()
        .filter_map(|decision| match &decision.intent {
            UnifiedIntent::ProcessBoost(process) => Some(process.target.name.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(names, vec!["Zulu", "Beta"]);
}

#[test]
fn planner_bounds_nomination_work_and_reports_capacity_pressure() {
    let state = state();
    let nominations = (0..=MAX_ACTION_NOMINATIONS)
        .map(|index| boost(&state, (index + 1) as u32, &format!("Process-{index:03}")))
        .collect();

    let plan = UnifiedHeads::new().plan(&state, HeadFactors::empty(), nominations);

    assert!(plan.rejections.contains(&PlanRejection::NominationCapacity));
    assert!(plan.decisions.len() <= 2);
}

#[test]
fn scored_nomination_rejects_forged_zero_origin_before_planning() {
    let state = state();
    let nomination = boost(&state, 12, "Editor");
    let invalid_origin = EvidenceOrigin {
        episode: 0,
        signal_family: SignalFamily::Causal,
        producer: ExpertId::Native,
        correlation_group: 0,
    };

    let result = ActionNomination::try_new_scored(
        nomination.identity,
        nomination.source,
        invalid_origin,
        nomination.intent,
        nomination.expected,
        nomination.probability,
        nomination.confidence,
        nomination.uncertainty,
        nomination.tier,
    );

    assert_eq!(result.unwrap_err(), "invalid evidence origin");
}

#[test]
fn duplicate_intent_winner_is_independent_of_arrival_order() {
    let state = state();
    let native = boost(&state, 12, "Editor");
    let mut learned = native.clone();
    learned.source = NominationSource::LearnedPolicy;
    learned.origin = origin(999, ExpertId::LearnedPolicy);

    let first = UnifiedHeads::new().plan(
        &state,
        HeadFactors::empty(),
        vec![learned.clone(), native.clone()],
    );
    let second = UnifiedHeads::new().plan(&state, HeadFactors::empty(), vec![native, learned]);

    assert_eq!(first.decisions.len(), 1);
    assert_eq!(second.decisions.len(), 1);
    assert_eq!(first.decisions[0].source, second.decisions[0].source);
    assert_eq!(first.decisions[0].intent, second.decisions[0].intent);
    assert_eq!(first.decisions[0].support, second.decisions[0].support);
    assert_eq!(first.decisions[0].proposal_id.sequence, 1);
    assert_eq!(second.decisions[0].proposal_id.sequence, 0);
    assert_eq!(first.terminal_records.len(), 2);
    assert!(first
        .terminal_records
        .iter()
        .any(|terminal| terminal.proposal_id.sequence == 0
            && terminal.reason == PlanningTerminalReason::DuplicateIntent));
    assert!(second
        .terminal_records
        .iter()
        .any(|terminal| terminal.proposal_id.sequence == 1
            && terminal.reason == PlanningTerminalReason::DuplicateIntent));
}

#[test]
fn risky_action_is_recommended_when_probability_or_confidence_is_not_high_enough() {
    let state = state();
    let mut nomination = freeze(&state, 12, "Editor");
    nomination.uncertainty = BoundedProbability::try_new(0.3).unwrap();

    let plan = UnifiedHeads::new().plan(&state, HeadFactors::empty(), vec![nomination]);

    assert!(plan.decisions.is_empty());
    assert_eq!(plan.recommendations.len(), 1);
    assert_eq!(plan.recommendations[0].route, DecisionRoute::Recommend);
    assert!(matches!(plan.outcome, PlanOutcome::Decided));
    assert!(CognitiveCore::materialize_unified(&plan).is_empty());
}

#[test]
fn learned_authority_can_move_a_clear_risky_action_from_recommend_to_apply() {
    let state = state();
    let mut nomination = freeze(&state, 12, "Editor");
    nomination.uncertainty = BoundedProbability::try_new(0.2).unwrap();

    let low = UnifiedHeads::new().plan_with_authority(
        &state,
        HeadFactors::empty(),
        vec![nomination.clone()],
        BoundedProbability::try_new(0.1).unwrap(),
    );
    assert!(low.decisions.is_empty());
    assert_eq!(low.recommendations.len(), 1);

    let high = UnifiedHeads::new().plan_with_authority(
        &state,
        HeadFactors::empty(),
        vec![nomination],
        BoundedProbability::try_new(0.9).unwrap(),
    );
    assert_eq!(high.decisions.len(), 1);
    assert!(high.recommendations.is_empty());
    assert_eq!(high.decisions[0].route, DecisionRoute::Apply);
    assert!(high.decisions[0].probability.get() > low.recommendations[0].probability.get());
}

#[test]
fn uncertainty_that_drops_a_strong_score_is_not_low_confidence() {
    let state = state();
    let mut nomination = boost(&state, 12, "Editor");
    nomination.uncertainty = BoundedProbability::try_new(0.6).unwrap();

    let plan = UnifiedHeads::new().plan(&state, HeadFactors::empty(), vec![nomination]);

    assert!(plan.decisions.is_empty());
    assert!(plan.recommendations.is_empty());
    assert_eq!(plan.abstentions.len(), 1);
    assert!(plan.terminals_account_for(1));
    assert_eq!(
        plan.terminal_records[0].reason,
        PlanningTerminalReason::AbstainedUncertain
    );
    assert!(matches!(
        plan.outcome,
        PlanOutcome::Abstained(PlanAbstentionReason::UncertainContext)
    ));
    assert!(matches!(
        plan.abstentions[0].intent,
        UnifiedIntent::ProcessBoost(_)
    ));
}

#[test]
fn low_confidence_keeps_a_typed_abstention_instead_of_guessing() {
    let state = state();
    let mut nomination = boost(&state, 12, "Editor");
    nomination.confidence = BoundedProbability::try_new(0.40).unwrap();
    nomination.producer_confidence = nomination.confidence;

    let plan = UnifiedHeads::new().plan(&state, HeadFactors::empty(), vec![nomination]);

    assert!(plan.decisions.is_empty());
    assert!(plan.recommendations.is_empty());
    assert_eq!(plan.abstentions.len(), 1);
    assert!(plan.terminals_account_for(1));
    assert_eq!(
        plan.terminal_records[0].reason,
        PlanningTerminalReason::AbstainedLowConfidence
    );
    assert!(matches!(
        plan.outcome,
        PlanOutcome::Abstained(PlanAbstentionReason::LowConfidence)
    ));
}

#[test]
fn no_candidates_is_an_explicit_abstention() {
    let state = state();
    let plan = UnifiedHeads::new().plan(&state, HeadFactors::empty(), Vec::new());

    assert!(matches!(
        plan.outcome,
        PlanOutcome::Abstained(PlanAbstentionReason::NoCandidate)
    ));
}

#[test]
fn planner_uses_stable_top_k_for_soft_actions() {
    let state = state();
    let plan = UnifiedHeads::new().plan(
        &state,
        HeadFactors::empty(),
        vec![
            boost(&state, 30, "Zulu"),
            boost(&state, 10, "Alpha"),
            boost(&state, 20, "Beta"),
        ],
    );

    assert_eq!(plan.decisions.len(), 2);
    let names: Vec<_> = plan
        .decisions
        .iter()
        .filter_map(|decision| match &decision.intent {
            UnifiedIntent::ProcessBoost(process) => Some(process.target.name.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(names, vec!["Alpha", "Beta"]);
}

#[test]
fn terminal_trace_is_bounded_and_excludes_process_details() {
    let state = state();
    let plan = UnifiedHeads::new().plan(
        &state,
        HeadFactors::empty(),
        vec![boost(&state, 30, "PrivateWindowName")],
    );
    let trace = serde_json::to_string(&plan.terminal_records).unwrap();

    assert!(plan.terminals_account_for(1));
    assert_eq!(plan.terminal_records.len(), 1);
    assert_eq!(
        plan.terminal_records[0].proposal_id.identity,
        state.identity
    );
    assert!(!trace.contains("PrivateWindowName"));
    assert!(!trace.contains("pid"));
    assert!(!trace.contains("path"));
}

#[test]
fn planner_abstains_when_the_action_relevant_sensor_is_unavailable() {
    let state = state_with_scheduling(RegionInput::unavailable());
    let plan = UnifiedHeads::new().plan(
        &state,
        HeadFactors::empty(),
        vec![boost(&state, 12, "Editor")],
    );

    assert!(plan.decisions.is_empty());
    assert!(plan.rejections.contains(&PlanRejection::UncertainContext));
}

#[test]
fn planner_allows_only_one_disruptive_action_per_cycle() {
    let state = state();
    let plan = UnifiedHeads::new().plan_with_authority(
        &state,
        HeadFactors::empty(),
        vec![freeze(&state, 30, "Zulu"), freeze(&state, 10, "Alpha")],
        BoundedProbability::try_new(0.9).unwrap(),
    );

    assert_eq!(plan.decisions.len(), 1);
    assert!(matches!(
        plan.decisions[0].intent,
        UnifiedIntent::ProcessFreeze(_)
    ));
    assert!(plan.rejections.contains(&PlanRejection::ActionBudget));
    assert_eq!(plan.recommendations.len(), 1);
    assert_eq!(plan.recommendations[0].route, DecisionRoute::Recommend);
    assert_eq!(
        plan.recommendations[0].withhold,
        Some(WithholdReason::ActionBudget)
    );
    assert!(plan.terminals_account_for(2));
    assert!(CognitiveCore::materialize_unified(&plan).len() <= 1);
}

#[test]
fn below_floor_overflow_stays_in_the_floor_distribution() {
    let state = state();
    let mut nominations = Vec::new();
    for pid in [11_u32, 12, 13] {
        let mut nomination = freeze(&state, pid, "Idle");
        let prior = BoundedProbability::try_new(0.70).unwrap();
        nomination.probability = prior;
        nomination.producer_probability = prior;
        nomination.confidence = prior;
        nomination.producer_confidence = prior;
        nomination.uncertainty = BoundedProbability::try_new(0.30).unwrap();
        nominations.push(nomination);
    }
    let plan = UnifiedHeads::new().plan(&state, HeadFactors::empty(), nominations);
    assert!(plan.decisions.is_empty());
    assert_eq!(plan.recommendations.len(), 2);
    assert!(plan
        .recommendations
        .iter()
        .all(|decision| decision.withhold == Some(WithholdReason::BelowApplyFloor)));
    assert_eq!(plan.budget_withheld, 1);
    assert_eq!(plan.floor_gap.producer, 3);
    assert!(plan.terminals_account_for(3));
}

#[test]
fn a_soft_apply_displaced_by_a_disruptive_apply_keeps_a_budget_reason() {
    let state = state();
    let plan = UnifiedHeads::new().plan_with_authority(
        &state,
        HeadFactors::empty(),
        vec![freeze(&state, 30, "Zulu"), boost(&state, 12, "Editor")],
        BoundedProbability::try_new(0.9).unwrap(),
    );
    assert_eq!(plan.decisions.len(), 1);
    assert!(matches!(
        plan.decisions[0].intent,
        UnifiedIntent::ProcessFreeze(_)
    ));
    assert_eq!(plan.recommendations.len(), 1);
    assert!(matches!(
        plan.recommendations[0].intent,
        UnifiedIntent::ProcessBoost(_)
    ));
    assert_eq!(
        plan.recommendations[0].withhold,
        Some(WithholdReason::ActionBudget)
    );
    assert_eq!(plan.floor_gap.binding_total(), 0);
    assert!(plan.terminals_account_for(2));
}

#[test]
fn selected_apply_has_exactly_one_terminal_materialization_result() {
    let state = state();
    let plan = UnifiedHeads::new().plan(
        &state,
        HeadFactors::empty(),
        vec![boost(&state, 12, "Editor")],
    );
    assert_eq!(plan.decisions.len(), 1);

    let report = CognitiveCore::materialize_unified_report(&plan);

    assert!(report.reconciles(plan.decisions.len()));
    assert_eq!(report.materialized_count(), 1);
    assert_eq!(report.count(MaterializationDisposition::Materialized), 1);
    assert_eq!(report.actions.len(), 1);
}

#[test]
fn unsupported_high_confidence_intent_is_recommended_before_materialization() {
    let state = state();
    let nomination = ActionNomination::try_new_scored(
        state.identity,
        NominationSource::SysctlGovernor,
        origin(991, ExpertId::Native),
        UnifiedIntent::NetworkPolicy(
            apollo_engine::engine::cognitive_contract::NetworkPolicyIntent {
                policy:
                    apollo_engine::engine::cognitive_contract::NetworkPolicyKind::BackgroundTransfer,
                ttl_cycles: 2,
            },
        ),
        ExpectedOutcome {
            objective: ActuatorObjective::PressureRelief,
            direction: OutcomeDirection::Improve,
            horizon_cycles: 2,
        },
        BoundedProbability::try_new(0.95).unwrap(),
        BoundedProbability::try_new(0.95).unwrap(),
        BoundedProbability::try_new(0.05).unwrap(),
        EvidenceTier::Gold,
    )
    .unwrap();

    let plan = UnifiedHeads::new().plan_with_authority(
        &state,
        HeadFactors::empty(),
        vec![nomination],
        BoundedProbability::try_new(0.95).unwrap(),
    );

    assert!(plan.decisions.is_empty());
    assert_eq!(plan.recommendations.len(), 1);
    assert!(plan
        .rejections
        .contains(&PlanRejection::UnsupportedActuator));
    let report = CognitiveCore::materialize_unified_report(&plan);
    assert!(report.reconciles(0));
    assert!(report.outcomes.is_empty());
}

#[test]
fn markov_prewarm_is_an_explicit_external_materialization_bridge() {
    let state = state();
    let nomination = ActionNomination::try_new_scored(
        state.identity,
        NominationSource::Markov,
        origin(992, ExpertId::Markov),
        UnifiedIntent::Prewarm(PrewarmIntent {
            application_class: "editor".into(),
            target: Some(CognitiveProcessTarget::try_new(12, "Editor".into(), 10, 0).unwrap()),
            ttl_cycles: 2,
        }),
        ExpectedOutcome {
            objective: ActuatorObjective::Responsiveness,
            direction: OutcomeDirection::Improve,
            horizon_cycles: 2,
        },
        BoundedProbability::try_new(0.95).unwrap(),
        BoundedProbability::try_new(0.95).unwrap(),
        BoundedProbability::try_new(0.05).unwrap(),
        EvidenceTier::Gold,
    )
    .unwrap();
    let plan = UnifiedHeads::new().plan_with_authority(
        &state,
        HeadFactors::empty(),
        vec![nomination],
        BoundedProbability::try_new(0.95).unwrap(),
    );
    assert_eq!(plan.decisions.len(), 1);

    let report = CognitiveCore::materialize_unified_report(&plan);

    assert!(report.reconciles(1));
    assert_eq!(report.materialized_count(), 1);
    assert!(
        report.actions.is_empty(),
        "prewarm is materialized by the daemon side bridge"
    );
}

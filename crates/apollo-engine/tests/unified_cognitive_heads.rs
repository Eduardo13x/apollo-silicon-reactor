use apollo_engine::engine::audit_types::DecisionReason;
use apollo_engine::engine::capability_graph::CapabilityGraph;
use apollo_engine::engine::cognitive_contract::{
    ActionNomination, BoundedProbability, CognitiveProcessTarget, EvidenceOrigin, ExpectedOutcome,
    ExpertId, IntentRationale, NominationSource, OutcomeDirection, ProcessIntent, SignalFamily,
    UnifiedIntent,
};
use apollo_engine::engine::cognitive_model::CognitiveCore;
use apollo_engine::engine::rsi::GenerationId;
use apollo_engine::engine::telemetry_medallion::{ActuatorObjective, EvidenceTier};
use apollo_engine::engine::unified_cognitive_heads::{
    FactorPolarity, HeadFactors, PlanRejection, TeacherSignal, UnifiedHeads,
};
use apollo_engine::engine::unified_cognitive_state::{
    RegionInput, UnifiedState, UnifiedStateInputs,
};
use apollo_engine::engine::world_state::{FeatureStore, WorldIdentity, WorldStateSnapshot};

fn state() -> UnifiedState {
    state_with_scheduling(RegionInput::fresh(vec![0.1]))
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
            workload: RegionInput::fresh(vec![0.1]),
            memory: RegionInput::fresh(vec![0.1]),
            scheduling,
            visual: RegionInput::fresh(vec![0.1]),
            io_network: RegionInput::fresh(vec![0.1]),
            media: RegionInput::fresh(vec![0.1]),
            energy_thermal: RegionInput::fresh(vec![0.1]),
            survival: RegionInput::fresh(vec![0.1]),
            temporal_causal: RegionInput::fresh(vec![0.1]),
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
    let plan = UnifiedHeads::new().plan(
        &state,
        HeadFactors::empty(),
        vec![freeze(&state, 30, "Zulu"), freeze(&state, 10, "Alpha")],
    );

    assert_eq!(plan.decisions.len(), 1);
    assert!(matches!(
        plan.decisions[0].intent,
        UnifiedIntent::ProcessFreeze(_)
    ));
    assert!(plan.rejections.contains(&PlanRejection::ActionBudget));
}

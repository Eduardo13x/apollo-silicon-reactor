use apollo_engine::engine::action_accumulator::{
    ActionPhase, EmitContext, MAX_ADAPTIVE_ENTRIES_PER_CYCLE,
};
use apollo_engine::engine::audit_types::DecisionReason;
use apollo_engine::engine::capability_graph::CapabilityGraph;
use apollo_engine::engine::cognitive_contract::{
    AccumulatedAction, ActionBatch, CognitiveIdentity, PlanningInputs, UnifiedIntent,
};
use apollo_engine::engine::cognitive_generation::ACTION_HEAD_INDEX;
use apollo_engine::engine::cognitive_runtime::{
    AisAwareness, AisFocus, CognitiveAbstentionReason, CognitiveDecisionState, CognitiveFailure,
    CognitiveRequest, CognitiveRollout, CognitiveRuntime, PerformanceAwareness, PerformanceFocus,
    RuntimeBenchmarkState,
};
use apollo_engine::engine::decision_ledger::DecisionId;
use apollo_engine::engine::rsi::GenerationId;
use apollo_engine::engine::telemetry_medallion::{ActuatorObjective, EvidenceTier};
use apollo_engine::engine::types::RootAction;
use apollo_engine::engine::unified_cognitive_learning::{
    AttributionQuality, GateOutcome, LearningEpisode, MeasuredEffect, RlcdOutcomeFeedback,
};
use apollo_engine::engine::unified_cognitive_state::{
    LegacyCoreSignals, RegionInput, UnifiedState, UnifiedStateInputs,
};
use apollo_engine::engine::world_state::{FeatureStore, WorldIdentity, WorldStateSnapshot};

fn identity() -> CognitiveIdentity {
    CognitiveIdentity::try_new(
        WorldIdentity {
            daemon_epoch: 1,
            revision: 2,
            capability_revision: 3,
            ..WorldIdentity::default()
        },
        GenerationId(4),
    )
    .unwrap()
}

fn boost() -> RootAction {
    RootAction::BoostProcess {
        pid: 7,
        name: "Editor".to_string(),
        reason: "interactive".to_string(),
        decision_reason: DecisionReason::InteractiveFocus,
        start_sec: 8,
        start_usec: 9,
    }
}

fn unfreeze() -> RootAction {
    RootAction::UnfreezeProcess {
        pid: 7,
        name: "Editor".to_string(),
        reason: "ttl-expired".to_string(),
        decision_reason: DecisionReason::HysteresisRecovery,
        start_sec: 8,
        start_usec: 9,
    }
}

#[test]
fn adaptive_legacy_actions_become_nominations_while_restore_stays_mechanical() {
    let batch = ActionBatch {
        entries: vec![
            AccumulatedAction::Mechanical {
                action: boost(),
                context: EmitContext::new(ActionPhase::Decide, "test", "adaptive"),
            },
            AccumulatedAction::Mechanical {
                action: unfreeze(),
                context: EmitContext::new(ActionPhase::FreezeExecutor, "test", "restore"),
            },
        ],
    };

    let PlanningInputs {
        nominations,
        mechanical,
        nominations_dropped,
    } = batch.into_planning_inputs(identity(), 12);

    assert!(matches!(
        nominations.first().map(|nomination| &nomination.intent),
        Some(UnifiedIntent::ProcessBoost(_))
    ));
    assert_eq!(mechanical.len(), 1);
    assert_eq!(nominations_dropped, 0);
    assert!(matches!(
        mechanical[0].0,
        RootAction::UnfreezeProcess { .. }
    ));
}

#[test]
fn terminal_planning_inputs_bound_adaptive_nominations_before_runtime() {
    let entries = (0..=MAX_ADAPTIVE_ENTRIES_PER_CYCLE)
        .map(|index| AccumulatedAction::Mechanical {
            action: RootAction::BoostProcess {
                pid: (index + 1) as u32,
                name: format!("Process-{index:03}"),
                reason: "capacity".to_string(),
                decision_reason: DecisionReason::InteractiveFocus,
                start_sec: 8,
                start_usec: index as u64,
            },
            context: EmitContext::new(ActionPhase::Decide, "test", "capacity"),
        })
        .collect();
    let planning = ActionBatch { entries }.into_planning_inputs(identity(), 12);

    assert_eq!(planning.nominations.len(), MAX_ADAPTIVE_ENTRIES_PER_CYCLE);
    assert_eq!(planning.nominations_dropped, 1);
    assert!(planning.mechanical.is_empty());
}
#[test]
fn shadow_never_materializes_an_adaptive_decision() {
    let mut runtime = CognitiveRuntime::new(CognitiveRollout::Shadow);
    let output = runtime.decide(CognitiveRequest::default());
    assert_eq!(output.status.materialized, 0);
    assert!(!output.may_materialize);
    assert!(matches!(
        output.decision_state,
        CognitiveDecisionState::Abstained(CognitiveAbstentionReason::StateUnavailable)
    ));
}

#[test]
fn generation_mismatch_is_reported_as_a_failure_not_as_uncertainty() {
    let mut runtime = CognitiveRuntime::new(CognitiveRollout::Active);
    let output = runtime.decide(CognitiveRequest {
        state: Some(state_for(GenerationId(9))),
        ..CognitiveRequest::default()
    });

    assert!(matches!(
        output.decision_state,
        CognitiveDecisionState::Failed(CognitiveFailure::GenerationMismatch)
    ));
    assert_eq!(output.status.failed, 1);
    assert_eq!(output.status.abstained, 0);
}

#[test]
fn runtime_refuses_a_non_descendant_generation() {
    let mut runtime = CognitiveRuntime::new(CognitiveRollout::Shadow);
    let sibling = apollo_engine::engine::cognitive_generation::CognitiveGeneration::new(
        GenerationId(2),
        Some(GenerationId(1)),
        1,
    );
    assert_eq!(runtime.activate(sibling), Err("generation-parent-mismatch"));
}

#[test]
fn runtime_rejects_duplicate_or_foreign_generation_learning() {
    let mut runtime = CognitiveRuntime::new(CognitiveRollout::Shadow);
    runtime.decide(CognitiveRequest {
        state: Some(state_for(GenerationId(0))),
        ..CognitiveRequest::default()
    });
    let episode = LearningEpisode {
        identity: CognitiveIdentity::try_new(identity().world, GenerationId(0)).unwrap(),
        decision_id: DecisionId(9),
        proposed: UnifiedIntent::from_root_action(&boost()).unwrap(),
        gate: GateOutcome::Blocked,
        terminal_reason: String::new(),
        evidence: Default::default(),
        tier: EvidenceTier::Bronze,
        attribution: AttributionQuality::ImportedOrUnknown,
        effect: None,
        predicted_effectiveness: None,
        rlcd_feedback: None,
        materialization_id: None,
        admission_id: None,
        execution_id: None,
        execution_result: String::new(),
    };
    runtime.observe(episode.clone()).unwrap();
    assert_eq!(runtime.observe(episode), Err("duplicate-learning-episode"));
    let foreign = LearningEpisode {
        identity: identity(),
        decision_id: DecisionId(10),
        proposed: UnifiedIntent::from_root_action(&boost()).unwrap(),
        gate: GateOutcome::Blocked,
        terminal_reason: String::new(),
        evidence: Default::default(),
        tier: EvidenceTier::Bronze,
        attribution: AttributionQuality::ImportedOrUnknown,
        effect: None,
        predicted_effectiveness: None,
        rlcd_feedback: None,
        materialization_id: None,
        admission_id: None,
        execution_id: None,
        execution_result: String::new(),
    };
    assert_eq!(
        runtime.observe(foreign),
        Err("learning-generation-mismatch")
    );
}

#[test]
fn processed_decision_survives_runtime_checkpoint_restore() {
    let mut runtime = CognitiveRuntime::new(CognitiveRollout::Active);
    runtime.decide(CognitiveRequest {
        state: Some(state_for(GenerationId(0))),
        ..CognitiveRequest::default()
    });
    let episode = LearningEpisode {
        identity: CognitiveIdentity::try_new(identity().world, GenerationId(0)).unwrap(),
        decision_id: DecisionId(77),
        proposed: UnifiedIntent::from_root_action(&boost()).unwrap(),
        gate: GateOutcome::Blocked,
        terminal_reason: String::new(),
        evidence: Default::default(),
        tier: EvidenceTier::Bronze,
        attribution: AttributionQuality::ImportedOrUnknown,
        effect: None,
        predicted_effectiveness: None,
        rlcd_feedback: None,
        materialization_id: None,
        admission_id: None,
        execution_id: None,
        execution_result: String::new(),
    };
    runtime.observe(episode.clone()).unwrap();
    let checkpoint = runtime.checkpoint();
    let generation = runtime.generation().clone();
    let mut restored =
        CognitiveRuntime::restore(CognitiveRollout::Active, generation, Some(checkpoint)).unwrap();
    restored.decide(CognitiveRequest {
        state: Some(state_for(GenerationId(0))),
        ..CognitiveRequest::default()
    });
    assert_eq!(restored.observe(episode), Err("duplicate-learning-episode"));
}

#[test]
fn runtime_rejects_stale_world_authority() {
    let mut runtime = CognitiveRuntime::new(CognitiveRollout::Active);
    runtime.decide(CognitiveRequest {
        state: Some(state_for(GenerationId(0))),
        ..CognitiveRequest::default()
    });
    let mut stale_world = identity().world;
    stale_world.daemon_epoch += 1;
    let episode = LearningEpisode {
        identity: CognitiveIdentity::try_new(stale_world, GenerationId(0)).unwrap(),
        decision_id: DecisionId(88),
        proposed: UnifiedIntent::from_root_action(&boost()).unwrap(),
        gate: GateOutcome::Blocked,
        terminal_reason: String::new(),
        evidence: Default::default(),
        tier: EvidenceTier::Bronze,
        attribution: AttributionQuality::ImportedOrUnknown,
        effect: None,
        predicted_effectiveness: None,
        rlcd_feedback: None,
        materialization_id: None,
        admission_id: None,
        execution_id: None,
        execution_result: String::new(),
    };
    assert_eq!(
        runtime.observe(episode),
        Err("learning-world-authority-mismatch")
    );
}

#[test]
fn runtime_rolls_back_only_to_its_parent_generation() {
    let parent = apollo_engine::engine::cognitive_generation::CognitiveGeneration::new(
        GenerationId(0),
        None,
        1,
    );
    let child = apollo_engine::engine::cognitive_generation::CognitiveGeneration::new(
        GenerationId(1),
        Some(GenerationId(0)),
        1,
    );
    let mut runtime = CognitiveRuntime::from_generation(CognitiveRollout::Active, child).unwrap();
    runtime.rollback_to(parent).unwrap();
    assert_eq!(runtime.generation().id, GenerationId(0));

    let unrelated = apollo_engine::engine::cognitive_generation::CognitiveGeneration::new(
        GenerationId(2),
        Some(GenerationId(1)),
        1,
    );
    assert_eq!(
        runtime.rollback_to(unrelated),
        Err("generation-rollback-target-mismatch")
    );
}

#[test]
fn generation_action_authority_changes_apply_vs_recommend_and_rolls_back() {
    let mut parent = apollo_engine::engine::cognitive_generation::CognitiveGeneration::new(
        GenerationId(0),
        None,
        1,
    );
    parent.head_authority[ACTION_HEAD_INDEX] = 0.5;
    let mut runtime =
        CognitiveRuntime::from_generation(CognitiveRollout::Active, parent.clone()).unwrap();

    let parent_state = state_for(GenerationId(0));
    let parent_planning = ActionBatch {
        entries: vec![AccumulatedAction::Mechanical {
            action: boost(),
            context: EmitContext::new(ActionPhase::Decide, "test", "adaptive"),
        }],
    }
    .into_planning_inputs(parent_state.identity, 12);
    let parent_output = runtime.decide(CognitiveRequest {
        state: Some(parent_state),
        nominations: parent_planning.nominations,
        ..CognitiveRequest::default()
    });
    assert_eq!(parent_output.plan.as_ref().unwrap().decisions.len(), 1);

    let mut child = apollo_engine::engine::cognitive_generation::CognitiveGeneration::new(
        GenerationId(1),
        Some(GenerationId(0)),
        1,
    );
    child.head_authority[ACTION_HEAD_INDEX] = 0.1;
    runtime.activate(child).unwrap();
    let child_state = state_for(GenerationId(1));
    let child_planning = ActionBatch {
        entries: vec![AccumulatedAction::Mechanical {
            action: boost(),
            context: EmitContext::new(ActionPhase::Decide, "test", "adaptive"),
        }],
    }
    .into_planning_inputs(child_state.identity, 13);
    let child_output = runtime.decide(CognitiveRequest {
        state: Some(child_state),
        nominations: child_planning.nominations,
        ..CognitiveRequest::default()
    });
    assert!(matches!(
        child_output.decision_state,
        CognitiveDecisionState::Recommended
    ));
    let child_plan = child_output.plan.as_ref().unwrap();
    assert!(child_plan.decisions.is_empty());
    assert_eq!(child_plan.recommendations.len(), 1);

    runtime.rollback_to(parent).unwrap();
    let restored_state = state_for(GenerationId(0));
    let restored_planning = ActionBatch {
        entries: vec![AccumulatedAction::Mechanical {
            action: boost(),
            context: EmitContext::new(ActionPhase::Decide, "test", "adaptive"),
        }],
    }
    .into_planning_inputs(restored_state.identity, 14);
    let restored_output = runtime.decide(CognitiveRequest {
        state: Some(restored_state),
        nominations: restored_planning.nominations,
        ..CognitiveRequest::default()
    });
    assert_eq!(restored_output.plan.as_ref().unwrap().decisions.len(), 1);
}

#[test]
fn harmful_rlcd_memory_survives_checkpoint_and_downshifts_routing() {
    let mut runtime = CognitiveRuntime::new(CognitiveRollout::Active);
    let world = identity().world;
    runtime.decide(CognitiveRequest {
        state: Some(state_for_pressure(GenerationId(0), 0.30)),
        ..CognitiveRequest::default()
    });

    for decision_id in 500..508 {
        runtime
            .observe(LearningEpisode {
                identity: CognitiveIdentity::try_new(world, GenerationId(0)).unwrap(),
                decision_id: DecisionId(decision_id),
                proposed: UnifiedIntent::from_root_action(&boost()).unwrap(),
                gate: GateOutcome::Admitted,
                terminal_reason: String::new(),
                evidence: Default::default(),
                tier: EvidenceTier::Gold,
                attribution: AttributionQuality::Local,
                // Raw measurement says the narrow signal moved, while the richer
                // counterfactual host utility says the optimization hurt.
                effect: Some(MeasuredEffect {
                    utility_delta: 0.20,
                    confidence: 0.95,
                }),
                predicted_effectiveness: Some(0.70),
                rlcd_feedback: Some(RlcdOutcomeFeedback {
                    objective: ActuatorObjective::Responsiveness,
                    horizon_cycles: 2,
                    pressure_before: 0.30,
                    effective: true,
                    utility: -0.20,
                    quality: 0.90,
                }),
                materialization_id: None,
                admission_id: None,
                execution_id: None,
                execution_result: String::new(),
            })
            .unwrap();
    }
    assert_eq!(runtime.rlcd_summary().mature_records, 1);
    assert_eq!(runtime.rlcd_summary().harmful_observations, 8);

    let checkpoint = runtime.checkpoint();
    let generation = runtime.generation().clone();
    let mut restored =
        CognitiveRuntime::restore(CognitiveRollout::Active, generation, Some(checkpoint)).unwrap();
    assert_eq!(restored.rlcd_summary().harmful_observations, 8);

    let state = state_for_pressure(GenerationId(0), 0.30);
    let planning = ActionBatch {
        entries: vec![AccumulatedAction::Mechanical {
            action: boost(),
            context: EmitContext::new(ActionPhase::Decide, "test", "adaptive"),
        }],
    }
    .into_planning_inputs(state.identity, 600);
    let output = restored.decide(CognitiveRequest {
        state: Some(state),
        nominations: planning.nominations,
        ..CognitiveRequest::default()
    });
    let plan = output.plan.as_ref().unwrap();
    assert!(plan.decisions.is_empty());
    assert!(plan.recommendations.is_empty());
    assert_eq!(plan.abstentions.len(), 1);
    assert!(plan.abstentions[0].probability.get() < 0.50);
    assert_eq!(output.status.rlcd_recalibrated, 1);
}

#[test]
fn ais_awareness_distinguishes_missing_evidence_from_real_optimization_demand() {
    assert!(
        AisAwareness::try_new(f32::NAN, 0.0, 0.7, 0.9, 1.0, 1.0, 0.9, 0.9, 0.9, 0.8, 0.5,).is_err()
    );

    let calm = AisAwareness::try_new(
        0.82, 0.00, 0.71, 0.94, 1.0, 0.98, 0.93, 0.91, 0.95, 0.55, 0.0,
    )
    .unwrap();
    assert_eq!(calm.focus(), AisFocus::Observe);

    let stressed =
        AisAwareness::try_new(0.82, 0.55, 0.90, 0.91, 0.9, 0.9, 0.9, 0.8, 0.9, 0.8, 0.7).unwrap();
    assert_eq!(stressed.focus(), AisFocus::Optimize);

    let unhealthy =
        AisAwareness::try_new(0.82, 0.10, 0.90, 0.60, 0.9, 0.9, 0.9, 0.6, 0.6, 0.8, 0.7).unwrap();
    assert_eq!(unhealthy.focus(), AisFocus::Recover);
}

#[test]
fn failed_decision_does_not_leave_stale_ais_awareness() {
    let mut runtime = CognitiveRuntime::new(CognitiveRollout::Active);
    let awareness = AisAwareness::try_new(
        0.82, 0.0, 0.71, 0.94, 1.0, 0.98, 0.93, 0.91, 0.95, 0.55, 0.0,
    )
    .unwrap();
    let performance = PerformanceAwareness::try_new(
        42.0, false, false, None, None, None, None, 0, 0, 0, 0, false, false,
    )
    .unwrap();
    runtime.decide(CognitiveRequest {
        state: Some(state_for(GenerationId(0))),
        ais_awareness: Some(awareness),
        performance_awareness: Some(performance),
        ..CognitiveRequest::default()
    });
    assert_eq!(runtime.ais_awareness(), Some(awareness));
    assert_eq!(runtime.performance_awareness(), Some(performance));

    runtime.decide(CognitiveRequest::default());
    assert_eq!(runtime.ais_awareness(), None);
    assert_eq!(runtime.performance_awareness(), None);
}

#[test]
fn ais_total_is_diagnostic_and_cannot_change_routing_authority() {
    let run = |awareness: AisAwareness| {
        let mut runtime = CognitiveRuntime::new(CognitiveRollout::Active);
        let state = state_for_pressure(GenerationId(0), 0.30);
        let planning = ActionBatch {
            entries: vec![AccumulatedAction::Mechanical {
                action: boost(),
                context: EmitContext::new(ActionPhase::Decide, "test", "adaptive"),
            }],
        }
        .into_planning_inputs(state.identity, 700);
        let output = runtime.decide(CognitiveRequest {
            state: Some(state),
            nominations: planning.nominations,
            ais_awareness: Some(awareness),
            ..CognitiveRequest::default()
        });
        let decision = output.plan.unwrap().decisions.remove(0);
        (
            decision.probability.get(),
            decision.confidence.get(),
            runtime.ais_awareness().unwrap().focus(),
        )
    };

    let low =
        AisAwareness::try_new(0.40, 0.00, 0.40, 0.95, 0.8, 0.8, 0.4, 0.9, 0.95, 0.4, 0.1).unwrap();
    let high =
        AisAwareness::try_new(0.98, 0.00, 1.00, 0.95, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 0.9).unwrap();
    let (low_p, low_c, low_focus) = run(low);
    let (high_p, high_c, high_focus) = run(high);

    assert_eq!((low_p, low_c), (high_p, high_c));
    assert_ne!(low_focus, high_focus);
}

#[test]
fn performance_awareness_distinguishes_health_evidence_from_regression() {
    assert!(PerformanceAwareness::try_new(
        f32::NAN,
        false,
        false,
        None,
        None,
        None,
        None,
        0,
        0,
        0,
        0,
        false,
        false,
    )
    .is_err());
    assert!(PerformanceAwareness::try_new(
        42.0,
        false,
        true,
        Some(40.0),
        Some(41.0),
        Some(f32::INFINITY),
        Some(0.95),
        8,
        8,
        1,
        2,
        false,
        false,
    )
    .is_err());

    let stable = PerformanceAwareness::try_new(
        42.0, false, false, None, None, None, None, 0, 0, 0, 0, false, false,
    )
    .unwrap();
    assert_eq!(stable.focus(), PerformanceFocus::Stable);
    assert_eq!(stable.benchmark_state(), RuntimeBenchmarkState::Unavailable);

    let collecting = PerformanceAwareness::try_new(
        42.0,
        false,
        true,
        Some(40.0),
        Some(41.0),
        Some(0.95),
        Some(0.95),
        8,
        8,
        1,
        2,
        false,
        false,
    )
    .unwrap();
    assert_eq!(
        collecting.benchmark_state(),
        RuntimeBenchmarkState::Collecting
    );
    assert_eq!(collecting.focus(), PerformanceFocus::Observe);
    assert_eq!(collecting.benchmark_progress(), Some(0.5));
    assert!((collecting.benchmark_ratio().unwrap() - 1.025).abs() < 1e-6);

    let elevated = PerformanceAwareness::try_new(
        75.0, false, false, None, None, None, None, 0, 0, 0, 0, false, false,
    )
    .unwrap();
    assert_eq!(elevated.focus(), PerformanceFocus::ElevatedCost);

    let benchmark_regression = PerformanceAwareness::try_new(
        42.0,
        false,
        true,
        Some(40.0),
        Some(43.0),
        Some(0.95),
        Some(0.95),
        16,
        16,
        2,
        2,
        false,
        false,
    )
    .unwrap();
    assert_eq!(
        benchmark_regression.benchmark_state(),
        RuntimeBenchmarkState::Regressed
    );
    assert_eq!(
        benchmark_regression.focus(),
        PerformanceFocus::BenchmarkRegression
    );

    let benchmark_fluidity_regression = PerformanceAwareness::try_new(
        42.0,
        false,
        true,
        Some(40.0),
        Some(41.0),
        Some(0.95),
        Some(0.90),
        16,
        16,
        2,
        2,
        false,
        false,
    )
    .unwrap();
    assert_eq!(
        benchmark_fluidity_regression.benchmark_state(),
        RuntimeBenchmarkState::Regressed
    );

    let benchmark_boundary = PerformanceAwareness::try_new(
        42.0,
        false,
        true,
        Some(40.0),
        Some(42.5),
        Some(0.95),
        Some(0.94),
        16,
        16,
        2,
        2,
        false,
        false,
    )
    .unwrap();
    assert_eq!(
        benchmark_boundary.benchmark_state(),
        RuntimeBenchmarkState::WithinBudget
    );

    let confounded = PerformanceAwareness::try_new(
        42.0,
        false,
        true,
        Some(40.0),
        Some(41.0),
        Some(0.95),
        Some(0.95),
        16,
        16,
        2,
        2,
        false,
        true,
    )
    .unwrap();
    assert_eq!(
        confounded.benchmark_state(),
        RuntimeBenchmarkState::Confounded
    );
    assert_eq!(confounded.focus(), PerformanceFocus::Observe);

    let fluidity = PerformanceAwareness::try_new(
        42.0, true, false, None, None, None, None, 0, 0, 0, 0, false, false,
    )
    .unwrap();
    assert_eq!(fluidity.focus(), PerformanceFocus::FluidityRisk);
}

#[test]
fn performance_awareness_is_diagnostic_and_cannot_change_routing_authority() {
    let run = |awareness: PerformanceAwareness| {
        let mut runtime = CognitiveRuntime::new(CognitiveRollout::Active);
        let state = state_for_pressure(GenerationId(0), 0.30);
        let planning = ActionBatch {
            entries: vec![AccumulatedAction::Mechanical {
                action: boost(),
                context: EmitContext::new(ActionPhase::Decide, "test", "adaptive"),
            }],
        }
        .into_planning_inputs(state.identity, 701);
        let output = runtime.decide(CognitiveRequest {
            state: Some(state),
            nominations: planning.nominations,
            performance_awareness: Some(awareness),
            ..CognitiveRequest::default()
        });
        let decision = output.plan.unwrap().decisions.remove(0);
        (
            decision.probability.get(),
            decision.confidence.get(),
            output.may_materialize,
            runtime.performance_awareness().unwrap().focus(),
        )
    };

    let stable = PerformanceAwareness::try_new(
        35.0, false, false, None, None, None, None, 0, 0, 0, 0, false, false,
    )
    .unwrap();
    let regressed = PerformanceAwareness::try_new(
        90.0,
        true,
        true,
        Some(40.0),
        Some(55.0),
        Some(0.95),
        Some(0.85),
        16,
        16,
        2,
        2,
        false,
        false,
    )
    .unwrap();
    let (stable_p, stable_c, stable_materialize, stable_focus) = run(stable);
    let (regressed_p, regressed_c, regressed_materialize, regressed_focus) = run(regressed);

    assert_eq!((stable_p, stable_c), (regressed_p, regressed_c));
    assert_eq!(stable_materialize, regressed_materialize);
    assert_ne!(stable_focus, regressed_focus);
}

#[test]
fn generation_changes_clear_cycle_local_performance_awareness() {
    let mut runtime = CognitiveRuntime::new(CognitiveRollout::Active);
    let parent = runtime.generation().clone();
    let awareness = PerformanceAwareness::try_new(
        42.0, false, false, None, None, None, None, 0, 0, 0, 0, false, false,
    )
    .unwrap();

    runtime.decide(CognitiveRequest {
        state: Some(state_for(GenerationId(0))),
        performance_awareness: Some(awareness),
        ..CognitiveRequest::default()
    });
    assert_eq!(runtime.performance_awareness(), Some(awareness));

    let child = apollo_engine::engine::cognitive_generation::CognitiveGeneration::new(
        GenerationId(1),
        Some(GenerationId(0)),
        1,
    );
    runtime.activate(child).unwrap();
    assert_eq!(runtime.performance_awareness(), None);

    runtime.decide(CognitiveRequest {
        state: Some(state_for(GenerationId(1))),
        performance_awareness: Some(awareness),
        ..CognitiveRequest::default()
    });
    assert_eq!(runtime.performance_awareness(), Some(awareness));

    runtime.rollback_to(parent).unwrap();
    assert_eq!(runtime.performance_awareness(), None);
}

#[test]
fn transaction_clone_does_not_resurrect_cycle_local_awareness() {
    let mut runtime = CognitiveRuntime::new(CognitiveRollout::Active);
    let ais =
        AisAwareness::try_new(0.82, 0.0, 0.90, 0.95, 0.9, 0.9, 0.9, 0.9, 0.95, 0.8, 0.7).unwrap();
    let performance = PerformanceAwareness::try_new(
        42.0, false, false, None, None, None, None, 0, 0, 0, 0, false, false,
    )
    .unwrap();
    runtime.decide(CognitiveRequest {
        state: Some(state_for(GenerationId(0))),
        ais_awareness: Some(ais),
        performance_awareness: Some(performance),
        ..CognitiveRequest::default()
    });
    assert_eq!(runtime.ais_awareness(), Some(ais));
    assert_eq!(runtime.performance_awareness(), Some(performance));

    let transaction_snapshot = runtime.clone();
    assert_eq!(
        transaction_snapshot.generation().id,
        runtime.generation().id
    );
    assert_eq!(transaction_snapshot.ais_awareness(), None);
    assert_eq!(transaction_snapshot.performance_awareness(), None);
}

fn state_for(generation: GenerationId) -> UnifiedState {
    state_for_optional_pressure(generation, None)
}

fn state_for_pressure(generation: GenerationId, pressure: f32) -> UnifiedState {
    state_for_optional_pressure(generation, Some(pressure))
}

fn state_for_optional_pressure(generation: GenerationId, pressure: Option<f32>) -> UnifiedState {
    let world = identity().world;
    let snapshot =
        WorldStateSnapshot::new(world, 1, FeatureStore::try_new(1, vec![0.2]).unwrap()).unwrap();
    let capabilities = CapabilityGraph::try_new(world.capability_revision, "test", vec![]).unwrap();
    UnifiedState::encode(
        &snapshot,
        &capabilities,
        UnifiedStateInputs {
            generation,
            workload: RegionInput::fresh(vec![0.1]),
            memory: RegionInput::fresh(vec![0.1]),
            scheduling: RegionInput::fresh(vec![0.1]),
            visual: RegionInput::fresh(vec![0.1]),
            io_network: RegionInput::fresh(vec![0.1]),
            media: RegionInput::fresh(vec![0.1]),
            energy_thermal: RegionInput::fresh(vec![0.1]),
            survival: RegionInput::fresh(vec![0.1]),
            temporal_causal: RegionInput::fresh(vec![0.1]),
            legacy: LegacyCoreSignals {
                pressure,
                ..LegacyCoreSignals::default()
            },
            ..UnifiedStateInputs::default()
        },
    )
    .unwrap()
}

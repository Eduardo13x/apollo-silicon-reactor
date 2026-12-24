use apollo_engine::engine::action_accumulator::{
    ActionPhase, EmitContext, MAX_ADAPTIVE_ENTRIES_PER_CYCLE,
};
use apollo_engine::engine::audit_types::DecisionReason;
use apollo_engine::engine::capability_graph::CapabilityGraph;
use apollo_engine::engine::cognitive_contract::{
    stamp_matching_admissions, AccumulatedAction, ActionBatch, ActionNomination,
    BoundedProbability, BoundedSupportSet, CognitiveDecisionContext, CognitiveIdentity,
    CognitiveProcessTarget, EvidenceOrigin, ExpectedOutcome, ExpertId, IntentRationale,
    NominationSource, OutcomeDirection, PlanningInputs, PrewarmIntent, ProcessIntent, SignalFamily,
    UnifiedIntent,
};
use apollo_engine::engine::cognitive_generation::{CognitiveGeneration, ACTION_HEAD_INDEX};
use apollo_engine::engine::cognitive_model::{CognitiveCore, MaterializationDisposition};
use apollo_engine::engine::cognitive_runtime::{
    AisAwareness, AisFocus, CognitiveAbstentionReason, CognitiveDecisionState, CognitiveFailure,
    CognitiveRequest, CognitiveRollout, CognitiveRuntime, EarlyTerminalReason,
    PerformanceAwareness, PerformanceFocus, RuntimeBenchmarkState,
};
use apollo_engine::engine::decision_ledger::{
    ActuatorDecisionOutcome, CycleDecisionEvents, DecisionId, DecisionLedger,
};
use apollo_engine::engine::execute_actions::decision_event_for_root_action;
use apollo_engine::engine::rsi::GenerationId;
use apollo_engine::engine::telemetry_medallion::{ActuatorObjective, EvidenceTier};
use apollo_engine::engine::types::RootAction;
use apollo_engine::engine::unified_cognitive_heads::{
    FloorBinding, PlanningTerminalReason, TeacherIntent, WithholdReason,
    DISRUPTIVE_APPLY_CONFIDENCE_FLOOR, DISRUPTIVE_APPLY_PROBABILITY_FLOOR,
    SOFT_APPLY_CONFIDENCE_FLOOR, SOFT_APPLY_PROBABILITY_FLOOR,
};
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
        mechanical_exceptions,
        nominations_dropped,
    } = batch.into_planning_inputs(identity(), 12);

    assert!(matches!(
        nominations.first().map(|nomination| &nomination.intent),
        Some(UnifiedIntent::ProcessBoost(_))
    ));
    assert_eq!(mechanical.len(), 1);
    assert_eq!(mechanical_exceptions.restoration, 1);
    assert_eq!(nominations_dropped, 0);
    assert!(matches!(
        mechanical[0].0,
        RootAction::UnfreezeProcess { .. }
    ));
}

#[test]
fn mechanical_bypasses_are_exhaustively_classified_and_counted() {
    use apollo_engine::engine::cognitive_contract::MechanicalExceptionCounts;

    let mut counts = MechanicalExceptionCounts::default();
    let exceptions = [
        unfreeze(),
        RootAction::set_sysctl(
            "kern.maxfiles",
            "65536",
            "maintenance",
            DecisionReason::PressureContext,
        ),
        RootAction::SetMemorystatus {
            pid: 12,
            priority: -1,
            reason: "memory-policy".to_string(),
            decision_reason: DecisionReason::PressureContext,
            start_sec: 1,
            start_usec: 0,
        },
        RootAction::QuarantineDaemon {
            daemon: "com.example.agent".to_string(),
            active: true,
            reason: "service-recovery".to_string(),
            decision_reason: DecisionReason::PressureContext,
        },
        RootAction::toggle_spotlight(false, "spotlight-policy", DecisionReason::PressureContext),
    ];
    for action in &exceptions {
        assert!(apollo_engine::engine::cognitive_contract::mechanical_exception(action).is_some());
        counts.record(action);
    }
    assert_eq!(counts.restoration, 1);
    assert_eq!(counts.kernel_maintenance, 1);
    assert_eq!(counts.memory_policy, 1);
    assert_eq!(counts.service_recovery, 1);
    assert_eq!(counts.spotlight_policy, 1);
    assert_eq!(
        apollo_engine::engine::cognitive_contract::mechanical_exception(&boost()),
        None
    );
}

#[test]
fn invalid_legacy_adaptive_identity_cannot_fall_through_as_mechanical() {
    let planning = ActionBatch {
        entries: vec![AccumulatedAction::Mechanical {
            action: boost(),
            context: EmitContext::new(ActionPhase::Decide, "test", "adaptive"),
        }],
    }
    .into_planning_inputs(identity(), 0);

    assert!(planning.nominations.is_empty());
    assert!(planning.mechanical.is_empty());
    assert_eq!(planning.nominations_dropped, 1);
    assert_eq!(planning.mechanical_exceptions, Default::default());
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
fn missing_world_state_keeps_a_bounded_terminal_for_each_nomination() {
    let planning = ActionBatch {
        entries: vec![AccumulatedAction::Mechanical {
            action: boost(),
            context: EmitContext::new(ActionPhase::Decide, "test", "adaptive"),
        }],
    }
    .into_planning_inputs(identity(), 12);
    let mut runtime = CognitiveRuntime::new(CognitiveRollout::Active);
    let output = runtime.decide(CognitiveRequest {
        nominations: planning.nominations,
        ..CognitiveRequest::default()
    });

    assert_eq!(output.early_terminals.len(), 1);
    assert_eq!(output.early_terminal_overflow, 0);
    assert_eq!(output.early_terminals[0].sequence, 0);
    assert_eq!(output.early_terminals[0].identity, None);
    assert_eq!(
        output.early_terminals[0].source,
        NominationSource::NativeTargeting
    );
    assert_eq!(
        output.early_terminals[0].reason,
        EarlyTerminalReason::StateUnavailable
    );

    let mut runtime = CognitiveRuntime::new(CognitiveRollout::Active);
    let output = runtime.decide(CognitiveRequest {
        unavailable_sources: vec![NominationSource::LegacyAdapter; 130],
        ..CognitiveRequest::default()
    });
    assert_eq!(output.early_terminals.len(), 128);
    assert_eq!(output.early_terminal_overflow, 2);
    assert_eq!(output.status.nominations_seen, 130);
}

#[test]
fn missing_world_state_terminalizes_teachers_and_unavailable_sources() {
    let planning = ActionBatch {
        entries: vec![AccumulatedAction::Mechanical {
            action: boost(),
            context: EmitContext::new(ActionPhase::Decide, "test", "adaptive"),
        }],
    }
    .into_planning_inputs(identity(), 12);
    let teacher = TeacherIntent::try_new(
        EvidenceOrigin::try_new(3, SignalFamily::Temporal, ExpertId::WorldModel, 9).unwrap(),
        UnifiedIntent::Prewarm(PrewarmIntent {
            application_class: "editor".to_string(),
            target: None,
            ttl_cycles: 1,
        }),
        ExpectedOutcome {
            objective: ActuatorObjective::Responsiveness,
            direction: apollo_engine::engine::cognitive_contract::OutcomeDirection::Improve,
            horizon_cycles: 2,
        },
        0.8,
        0.8,
        0.1,
        EvidenceTier::Bronze,
    )
    .unwrap();
    let mut runtime = CognitiveRuntime::new(CognitiveRollout::Active);
    let output = runtime.decide(CognitiveRequest {
        nominations: planning.nominations,
        teacher_intents: vec![teacher],
        unavailable_sources: vec![NominationSource::Markov],
        ..CognitiveRequest::default()
    });

    assert_eq!(output.early_terminals.len(), 3);
    assert_eq!(output.early_terminal_overflow, 0);
    assert_eq!(
        output
            .early_terminals
            .iter()
            .map(|terminal| terminal.source)
            .collect::<Vec<_>>(),
        vec![
            NominationSource::NativeTargeting,
            NominationSource::WorldModel,
            NominationSource::Markov,
        ]
    );
    assert!(output.early_terminals.iter().all(|terminal| {
        terminal.identity.is_none() && terminal.reason == EarlyTerminalReason::StateUnavailable
    }));
}

#[test]
fn generation_mismatch_is_reported_as_a_failure_not_as_uncertainty() {
    let mut runtime = CognitiveRuntime::new(CognitiveRollout::Active);
    let state = state_for(GenerationId(9));
    let planning = ActionBatch {
        entries: vec![AccumulatedAction::Mechanical {
            action: boost(),
            context: EmitContext::new(ActionPhase::Decide, "test", "adaptive"),
        }],
    }
    .into_planning_inputs(state.identity, 12);
    let output = runtime.decide(CognitiveRequest {
        state: Some(state),
        nominations: planning.nominations,
        ..CognitiveRequest::default()
    });

    assert!(matches!(
        output.decision_state,
        CognitiveDecisionState::Failed(CognitiveFailure::GenerationMismatch)
    ));
    assert_eq!(output.status.failed, 1);
    assert_eq!(output.status.abstained, 0);
    assert_eq!(output.early_terminals.len(), 1);
    assert_eq!(
        output.early_terminals[0].reason,
        EarlyTerminalReason::GenerationMismatch
    );
}

#[test]
fn malformed_teacher_input_terminalizes_teachers_and_existing_nominations_once() {
    let state = state_for(GenerationId(0));
    let state_identity = state.identity;
    let planning = ActionBatch {
        entries: vec![AccumulatedAction::Mechanical {
            action: boost(),
            context: EmitContext::new(ActionPhase::Decide, "test", "adaptive"),
        }],
    }
    .into_planning_inputs(state.identity, 12);
    let mut teacher = TeacherIntent::try_new(
        EvidenceOrigin::try_new(3, SignalFamily::Temporal, ExpertId::WorldModel, 9).unwrap(),
        UnifiedIntent::Prewarm(PrewarmIntent {
            application_class: "editor".to_string(),
            target: None,
            ttl_cycles: 1,
        }),
        ExpectedOutcome {
            objective: ActuatorObjective::Responsiveness,
            direction: apollo_engine::engine::cognitive_contract::OutcomeDirection::Improve,
            horizon_cycles: 2,
        },
        0.8,
        0.8,
        0.1,
        EvidenceTier::Bronze,
    )
    .unwrap();
    teacher.intent = UnifiedIntent::Prewarm(PrewarmIntent {
        application_class: String::new(),
        target: None,
        ttl_cycles: 0,
    });

    let mut runtime = CognitiveRuntime::new(CognitiveRollout::Active);
    let output = runtime.decide(CognitiveRequest {
        state: Some(state),
        nominations: planning.nominations,
        teacher_intents: vec![teacher],
        ..CognitiveRequest::default()
    });

    assert!(matches!(
        output.decision_state,
        CognitiveDecisionState::Failed(CognitiveFailure::InvalidTeacherInput)
    ));
    assert_eq!(output.early_terminals.len(), 2);
    assert_eq!(output.early_terminal_overflow, 0);
    assert_eq!(output.early_terminals[0].sequence, 0);
    assert_eq!(
        output.early_terminals[0].source,
        NominationSource::NativeTargeting
    );
    assert_eq!(output.early_terminals[1].sequence, 1);
    assert_eq!(
        output.early_terminals[1].source,
        NominationSource::WorldModel
    );
    assert!(output.early_terminals.iter().all(|terminal| {
        terminal.identity == Some(state_identity)
            && terminal.reason == EarlyTerminalReason::InvalidTeacherInput
    }));
}

#[test]
fn oversized_teacher_batch_has_bounded_exact_early_terminal_overflow() {
    let state = state_for(GenerationId(0));
    let state_identity = state.identity;
    let teacher = TeacherIntent::try_new(
        EvidenceOrigin::try_new(3, SignalFamily::Temporal, ExpertId::WorldModel, 9).unwrap(),
        UnifiedIntent::Prewarm(PrewarmIntent {
            application_class: "editor".to_string(),
            target: None,
            ttl_cycles: 1,
        }),
        ExpectedOutcome {
            objective: ActuatorObjective::Responsiveness,
            direction: apollo_engine::engine::cognitive_contract::OutcomeDirection::Improve,
            horizon_cycles: 2,
        },
        0.8,
        0.8,
        0.1,
        EvidenceTier::Bronze,
    )
    .unwrap();
    let teacher_count = apollo_engine::engine::unified_cognitive_heads::MAX_TEACHER_INTENTS + 3;
    let mut runtime = CognitiveRuntime::new(CognitiveRollout::Active);
    let output = runtime.decide(CognitiveRequest {
        state: Some(state),
        teacher_intents: vec![teacher; teacher_count],
        ..CognitiveRequest::default()
    });

    assert!(matches!(
        output.decision_state,
        CognitiveDecisionState::Failed(CognitiveFailure::InvalidTeacherInput)
    ));
    assert_eq!(output.status.nominations_seen, teacher_count as u64);
    assert_eq!(output.early_terminals.len(), teacher_count);
    assert_eq!(output.early_terminal_overflow, 0);
    assert!(output
        .early_terminals
        .iter()
        .enumerate()
        .all(|(index, terminal)| {
            terminal.sequence == index as u32
                && terminal.source == NominationSource::WorldModel
                && terminal.identity == Some(state_identity)
                && terminal.reason == EarlyTerminalReason::InvalidTeacherInput
        }));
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
    assert!(runtime.is_current_for(episode.identity));
    runtime.begin_cycle();
    assert!(!runtime.is_current_for(episode.identity));
    assert_eq!(
        runtime.observe(episode.clone()),
        Err("learning-world-unavailable")
    );
    runtime.decide(CognitiveRequest {
        state: Some(state_for(GenerationId(0))),
        ..CognitiveRequest::default()
    });
    runtime.decide(CognitiveRequest::default());
    assert!(!runtime.is_current_for(episode.identity));
    assert_eq!(
        runtime.observe(episode.clone()),
        Err("learning-world-unavailable")
    );
    runtime.decide(CognitiveRequest {
        state: Some(state_for(GenerationId(0))),
        ..CognitiveRequest::default()
    });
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
                materialization_id: Some(decision_id),
                admission_id: Some(decision_id.saturating_add(1)),
                execution_id: Some(decision_id.saturating_add(2)),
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

#[test]
fn missing_actuator_lineage_is_terminal_and_does_not_train() {
    let mut runtime = CognitiveRuntime::new(CognitiveRollout::Active);
    let episode = LearningEpisode {
        identity: CognitiveIdentity::try_new(identity().world, GenerationId(0)).unwrap(),
        decision_id: DecisionId(14),
        proposed: UnifiedIntent::ProcessBoost(ProcessIntent {
            target: CognitiveProcessTarget::try_new(7, "Editor".into(), 8, 0).unwrap(),
            rationale: IntentRationale {
                reason: "interactive".into(),
                decision_reason: DecisionReason::InteractiveFocus,
            },
        }),
        gate: GateOutcome::Admitted,
        terminal_reason: String::new(),
        evidence: BoundedSupportSet::new(),
        tier: EvidenceTier::Gold,
        attribution: AttributionQuality::Local,
        effect: Some(MeasuredEffect {
            utility_delta: -0.5,
            confidence: 0.9,
        }),
        predicted_effectiveness: None,
        rlcd_feedback: None,
        materialization_id: None,
        admission_id: None,
        execution_id: None,
        execution_result: String::new(),
    };
    assert_eq!(
        runtime.observe(episode.clone()).unwrap_err(),
        "learning-world-unavailable"
    );
    assert_eq!(runtime.status().learning_lineage_rejected, 0);
    assert!(!CognitiveRuntime::learning_handoff_is_terminal(
        "learning-world-unavailable"
    ));
    runtime.decide(CognitiveRequest {
        state: Some(state_for(GenerationId(0))),
        ..CognitiveRequest::default()
    });
    let authority = runtime.learning().action_authority();
    let error = runtime.observe(episode.clone()).unwrap_err();
    assert_eq!(
        error,
        "actuator learning requires materialization, admission, and execution lineage"
    );
    assert!(CognitiveRuntime::learning_handoff_is_terminal(error));
    assert_eq!(runtime.status().learning_lineage_rejected, 1);
    assert_eq!(runtime.learning().action_authority(), authority);
    assert_eq!(runtime.observe(episode).unwrap_err(), error);
    assert_eq!(runtime.status().learning_lineage_rejected, 2);
    assert_eq!(runtime.learning().action_authority(), authority);
}

/// Why Recommend is the live Apply=0 outcome.
///
/// Soft Apply requires both scores at once:
/// `p' >= 0.60` and `c' >= 0.60`. Disruptive stays at 0.75.
/// RLCD may only lower a producer:
/// `p' = min(p, effectiveness_ceiling)` and
/// `c' = min(c, brier_ceiling)`.
/// The Brier ceiling rises to the unchanged floor only after the
/// effectiveness ceiling has already cleared that floor. A ceiling in
/// `[0.50, 0.60)` therefore stays Recommend, binding CalibrationCap, and
/// produces zero projections.
#[test]
fn why_recommend_is_the_apply_floor_without_moving_it() {
    assert_eq!(SOFT_APPLY_PROBABILITY_FLOOR, 0.60);
    assert_eq!(SOFT_APPLY_CONFIDENCE_FLOOR, 0.60);
    assert_eq!(DISRUPTIVE_APPLY_PROBABILITY_FLOOR, 0.75);
    assert_eq!(DISRUPTIVE_APPLY_CONFIDENCE_FLOOR, 0.75);

    // Two useful and six harmful observations. The one-sided 95% effectiveness
    // bound stays under 0.60, so a 0.90 producer is capped into the recommend
    // band and never reaches projection.
    let mut weak = trained_boost_runtime(&[0.20, 0.20, -0.25, -0.25, -0.25, -0.25, -0.25, -0.25]);
    let weak_authority = weak.learning().action_authority();
    assert!(weak_authority <= 0.5);
    let weak_plan = decide_boost(&mut weak);
    assert!(weak_plan.decisions.is_empty());
    assert_eq!(weak_plan.recommendations.len(), 1);
    let recommendation = &weak_plan.recommendations[0];
    assert_eq!(
        recommendation.withhold,
        Some(WithholdReason::BelowApplyFloor)
    );
    assert_eq!(
        recommendation.floor_binding,
        Some(FloorBinding::CalibrationCap)
    );
    let probability = recommendation.probability.get();
    let confidence = recommendation.confidence.get();
    assert!(
        (0.50..0.60).contains(&probability),
        "calibrated probability {probability} must sit in the recommend band"
    );
    assert!(confidence < SOFT_APPLY_CONFIDENCE_FLOOR);
    assert!(confidence + f32::EPSILON >= 0.50);
    let weak_report = CognitiveCore::materialize_unified_report(&weak_plan);
    let weak_bridge = weak_report.bridge_resolution();
    assert_eq!(weak_bridge.attempted, 0);
    assert_eq!(weak_bridge.resolved, 0);
    assert_eq!(weak_bridge.failed, 0);
    assert_eq!(weak_report.materialized_count(), 0);
    assert!(weak_plan.terminal_records.iter().any(|terminal| {
        terminal.proposal_id == recommendation.proposal_id
            && terminal.reason == PlanningTerminalReason::RecommendationCalibrationFloor
    }));
    assert_eq!(weak.status().recommend_below_apply_floor, 1);
    assert_eq!(weak.status().apply_selected, 0);
    assert_eq!(weak.status().apply_floor_gap.calibration, 1);
    assert!(weak.status().rlcd_probability_capped >= 1);
    assert_eq!(weak.learning().action_authority(), weak_authority);
    assert!(weak.learning().action_authority() <= 0.5);

    // Three useful and five harmful observations keep the effectiveness bound
    // above 0.60. The same 0.90 producer, the same floors, and the same
    // authority prior then select Apply and project one boost.
    let mut strong = trained_boost_runtime(&[0.20, 0.20, 0.20, -0.25, -0.25, -0.25, -0.25, -0.25]);
    assert!(strong.learning().action_authority() <= 0.5);
    let strong_plan = decide_boost(&mut strong);
    assert_eq!(strong_plan.decisions.len(), 1);
    assert!(strong_plan.recommendations.is_empty());
    assert!(strong_plan.decisions[0].withhold.is_none());
    assert!(strong_plan.decisions[0].probability.get() >= SOFT_APPLY_PROBABILITY_FLOOR);
    assert!(
        strong_plan.decisions[0].confidence.get() + f32::EPSILON >= SOFT_APPLY_CONFIDENCE_FLOOR
    );
    let strong_report = CognitiveCore::materialize_unified_report(&strong_plan);
    let strong_bridge = strong_report.bridge_resolution();
    assert_eq!(strong_bridge.attempted, 1);
    assert_eq!(strong_bridge.resolved, 1);
    assert_eq!(strong_bridge.failed, 0);
    assert_eq!(strong_report.materialized_count(), 1);
    assert_eq!(strong_report.actions.len(), 1);
    assert_eq!(
        strong_report.outcomes[0].proposal_id,
        strong_plan.decisions[0].proposal_id
    );
    assert_ne!(strong_report.outcomes[0].materialization_id, 0);
    assert_eq!(
        strong_report.outcomes[0].disposition,
        MaterializationDisposition::Materialized
    );
    assert!(strong_plan.terminal_records.iter().any(|terminal| {
        terminal.proposal_id == strong_plan.decisions[0].proposal_id
            && terminal.reason == PlanningTerminalReason::Apply
    }));
    assert_eq!(strong.status().apply_selected, 1);
    assert_eq!(strong.status().apply_floor_gap.calibration, 0);
    assert!(strong.learning().action_authority() <= 0.5);
}

/// An Apply that clears the floor receives one materialization id and one
/// admission id. Further measured harm on that same family drops the next
/// nomination back under the floor. The floor values stay 0.60 and 0.75.
#[test]
fn admitted_apply_stops_after_measured_harm_without_moving_floors() {
    assert_eq!(SOFT_APPLY_PROBABILITY_FLOOR, 0.60);
    assert_eq!(SOFT_APPLY_CONFIDENCE_FLOOR, 0.60);
    assert_eq!(DISRUPTIVE_APPLY_PROBABILITY_FLOOR, 0.75);
    assert_eq!(DISRUPTIVE_APPLY_CONFIDENCE_FLOOR, 0.75);

    let mut runtime = trained_boost_runtime(&[0.20, 0.20, 0.20, -0.25, -0.25, -0.25, -0.25, -0.25]);
    let plan = decide_boost(&mut runtime);
    let decision = &plan.decisions[0];
    let report = CognitiveCore::materialize_unified_report(&plan);
    assert_eq!(report.materialized_count(), 1);
    assert_eq!(
        report.outcomes[0].disposition,
        MaterializationDisposition::Materialized
    );
    let mut admitted = CognitiveDecisionContext::try_new_scored_with_proposal(
        plan.identity,
        decision.intent.clone(),
        decision.support.clone(),
        decision.expected.clone(),
        decision.producer_probability,
        decision.producer_confidence,
        Some(decision.proposal_id),
    )
    .unwrap();
    admitted.stamp_materialization(
        report.outcomes[0].materialization_id,
        report.outcomes[0].terminal_reason,
    );
    let mut blocked = admitted.clone();
    stamp_matching_admissions(std::slice::from_mut(&mut admitted), &report.actions, &[]);
    stamp_matching_admissions(
        std::slice::from_mut(&mut blocked),
        &[],
        &[(report.actions[0].clone(), "budget:minute-cap")],
    );
    let admitted_id = admitted
        .admission_id()
        .expect("an Apply has an admission id");
    let blocked_id = blocked
        .admission_id()
        .expect("a budget block has an admission id");
    assert_ne!(admitted_id, 0);
    assert_ne!(blocked_id, 0);
    assert_ne!(admitted_id, blocked_id);
    assert_eq!(admitted.admission_reason(), "admitted");
    assert_eq!(blocked.admission_reason(), "budget:minute-cap");

    for index in 0..4 {
        runtime
            .observe(measured_boost_episode(20 + index, -0.25))
            .unwrap();
    }
    let authority = runtime.learning().action_authority();
    assert!(authority <= 0.5);
    let next = decide_boost(&mut runtime);
    assert!(next.decisions.is_empty());
    assert_eq!(
        CognitiveCore::materialize_unified_report(&next).materialized_count(),
        0
    );
    let stopped = next
        .recommendations
        .first()
        .map(|decision| decision.probability.get())
        .or_else(|| {
            next.abstentions
                .first()
                .map(|decision| decision.probability.get())
        })
        .expect("the harmed family still has a terminal score");
    assert!(stopped < SOFT_APPLY_PROBABILITY_FLOOR);
    assert_eq!(runtime.learning().action_authority(), authority);
}

/// Eight raw windows of +0.20 would look like gains. The Apollo lesson is
/// −0.25 on each of them. The next decision must withhold Apply, and the
/// one-way authority ratchet must fall. The floors stay 0.60 and 0.75.
#[test]
fn positive_raw_window_does_not_hide_apollo_harm_from_the_next_decision() {
    assert_eq!(SOFT_APPLY_PROBABILITY_FLOOR, 0.60);
    assert_eq!(SOFT_APPLY_CONFIDENCE_FLOOR, 0.60);
    assert_eq!(DISRUPTIVE_APPLY_PROBABILITY_FLOOR, 0.75);
    assert_eq!(DISRUPTIVE_APPLY_CONFIDENCE_FLOOR, 0.75);

    let generation = CognitiveGeneration::new(GenerationId(4), Some(GenerationId(0)), 1);
    let mut runtime =
        CognitiveRuntime::from_generation(CognitiveRollout::Active, generation).unwrap();
    runtime.decide(CognitiveRequest {
        state: Some(state_for_pressure(GenerationId(4), 0.30)),
        ..CognitiveRequest::default()
    });
    for index in 0..8 {
        runtime
            .observe(measured_boost_episode_split(1_000 + index, 0.20, -0.25))
            .unwrap();
    }

    let summary = runtime.learning().rlcd_summary();
    assert_eq!(summary.harmful_observations, 8);
    assert_eq!(summary.useful_observations, 0);
    let authority = runtime.learning().action_authority();
    assert!(authority < 0.5);
    assert!(authority <= 0.5);

    let plan = decide_boost(&mut runtime);
    assert!(plan.decisions.is_empty());
    assert_eq!(
        CognitiveCore::materialize_unified_report(&plan).materialized_count(),
        0
    );
    assert_eq!(runtime.status().apply_selected, 0);
    let scored = plan
        .recommendations
        .first()
        .map(|decision| decision.probability.get())
        .or_else(|| {
            plan.abstentions
                .first()
                .map(|abstention| abstention.probability.get())
        })
        .expect("the harmed family still has a terminal score");
    assert!(scored < SOFT_APPLY_PROBABILITY_FLOOR);
    assert_eq!(runtime.learning().action_authority(), authority);
    assert_eq!(SOFT_APPLY_PROBABILITY_FLOOR, 0.60);
    assert_eq!(DISRUPTIVE_APPLY_PROBABILITY_FLOOR, 0.75);
}

/// A broker failure is an execution receipt, not a measured effect. It keeps
/// the errno text and a `failed` execution id, distinct from `applied`, and
/// leaves an Apply that still clears 0.60 eligible.
#[test]
fn broker_failure_does_not_cancel_an_apply_the_floor_still_allows() {
    assert_eq!(SOFT_APPLY_PROBABILITY_FLOOR, 0.60);
    assert_eq!(SOFT_APPLY_CONFIDENCE_FLOOR, 0.60);

    let mut runtime = trained_boost_runtime(&[0.20, 0.20, 0.20, -0.25, -0.25, -0.25, -0.25, -0.25]);
    let plan = decide_boost(&mut runtime);
    let decision = &plan.decisions[0];
    let report = CognitiveCore::materialize_unified_report(&plan);
    let action = report.actions[0].clone();
    let mut context = CognitiveDecisionContext::try_new_scored_with_proposal(
        plan.identity,
        decision.intent.clone(),
        decision.support.clone(),
        decision.expected.clone(),
        decision.producer_probability,
        decision.producer_confidence,
        Some(decision.proposal_id),
    )
    .unwrap();
    context.stamp_materialization(
        report.outcomes[0].materialization_id,
        report.outcomes[0].terminal_reason,
    );
    stamp_matching_admissions(std::slice::from_mut(&mut context), &[action.clone()], &[]);
    let admission_id = context.admission_id().expect("the failure was admitted");

    let mut events = CycleDecisionEvents::default();
    let mut event = decision_event_for_root_action(
        &action,
        ActuatorDecisionOutcome::Failed,
        "(os error 3)".to_string(),
    );
    event.set_cycle(9);
    events.push(event);
    assert_eq!(events.attach_cognitive_contexts(&[context]), 1);
    events.stamp_execution_lineage();
    let failed = &events.as_slice()[0];
    let failed_context = failed
        .proposal
        .cognitive_context
        .as_ref()
        .expect("the failure keeps its decision");
    let execution_id = failed_context
        .execution_id()
        .expect("a failed syscall is an execution result");
    assert_eq!(
        execution_id,
        apollo_engine::engine::cognitive_contract::execution_id_for(admission_id, "failed")
    );
    assert_ne!(
        execution_id,
        apollo_engine::engine::cognitive_contract::execution_id_for(admission_id, "applied")
    );
    assert_eq!(failed_context.execution_result(), "failed");
    assert_eq!(failed_context.admission_id(), Some(admission_id));

    let mut ledger = DecisionLedger::new();
    let settled = ledger.ingest_cycle_events(&mut events);
    assert_eq!(settled.len(), 1);
    let ready = ledger.learning_ready(9);
    assert_eq!(ready.len(), 1);
    assert_eq!(ready[0].gate, GateOutcome::Failed);
    assert_eq!(ready[0].terminal_reason, "(os error 3)");
    assert!(ready[0].effect.is_none());
    assert_eq!(ready[0].execution_id, Some(execution_id));
    assert_eq!(ready[0].execution_result, "failed");

    let authority = runtime.learning().action_authority();
    let observations = runtime.learning().rlcd_summary().observations;
    runtime.observe(ready.into_iter().next().unwrap()).unwrap();
    assert_eq!(runtime.learning().action_authority(), authority);
    assert_eq!(runtime.learning().rlcd_summary().observations, observations);
    assert!(authority <= 0.5);

    let next = decide_boost(&mut runtime);
    assert_eq!(next.decisions.len(), 1);
    assert!(next.decisions[0].probability.get() >= SOFT_APPLY_PROBABILITY_FLOOR);
    assert!(next.decisions[0].confidence.get() + f32::EPSILON >= SOFT_APPLY_CONFIDENCE_FLOOR);
    assert_eq!(
        CognitiveCore::materialize_unified_report(&next).materialized_count(),
        1
    );
}

fn trained_boost_runtime(utilities: &[f32]) -> CognitiveRuntime {
    let generation = CognitiveGeneration::new(GenerationId(4), Some(GenerationId(0)), 1);
    let mut runtime =
        CognitiveRuntime::from_generation(CognitiveRollout::Active, generation).unwrap();
    runtime.decide(CognitiveRequest {
        state: Some(state_for_pressure(GenerationId(4), 0.30)),
        ..CognitiveRequest::default()
    });
    for (index, utility) in utilities.iter().copied().enumerate() {
        runtime
            .observe(measured_boost_episode(1_000 + index as u64, utility))
            .unwrap();
    }
    runtime
}

#[test]
fn incremental_calibration_keeps_plan_identity_and_expiry_live() {
    let mut runtime = trained_boost_runtime(&[-0.2; 16]);
    let before = runtime.status().rlcd_compiled_bounds_reads;
    for revision in 2..12 {
        let mut state = state_for_pressure(GenerationId(4), 0.30);
        state.identity.world.revision = revision;
        let mut candidate = boost_nomination();
        candidate.identity = state.identity;
        let identity = state.identity;
        let output = runtime.decide(CognitiveRequest {
            state: Some(state),
            nominations: vec![candidate],
            ..CognitiveRequest::default()
        });
        let plan = output.plan.unwrap();
        assert_eq!(plan.identity, identity);
        assert!(plan.terminals_account_for(1));
        for terminal in plan.terminal_records {
            assert_eq!(terminal.proposal_id.identity, identity);
        }
    }
    assert_eq!(runtime.status().rlcd_compiled_bounds_reads - before, 10);
    let mut expired_state = state_for_pressure(GenerationId(4), 0.30);
    expired_state.identity.world.revision = 100;
    let mut candidate = boost_nomination();
    candidate.identity = expired_state.identity;
    runtime.decide(CognitiveRequest {
        state: Some(expired_state),
        nominations: vec![candidate],
        ..CognitiveRequest::default()
    });
    assert_eq!(
        runtime.status().rlcd_compiled_bounds_reads - before,
        10,
        "cached coefficients cannot bypass the 64-revision authority window"
    );
}

#[test]
fn restored_unscoped_calibration_does_not_deadlock_typed_boost_materialization() {
    let old = trained_boost_runtime(&[-1.0; 32]);
    let mut checkpoint = serde_json::to_value(old.checkpoint()).unwrap();
    for record in checkpoint["learning"]["rlcd_memory"]
        .as_array_mut()
        .unwrap()
    {
        record["evidence_identity"] = serde_json::Value::Null;
    }
    for authority in [0.5, 0.0] {
        let mut generation = CognitiveGeneration::new(GenerationId(4), Some(GenerationId(0)), 1);
        generation.head_authority[ACTION_HEAD_INDEX] = authority;
        let mut runtime = CognitiveRuntime::restore(
            CognitiveRollout::Active,
            generation,
            Some(serde_json::from_value(checkpoint.clone()).unwrap()),
        )
        .unwrap();
        let mut candidate = boost_nomination();
        candidate.uncertainty = BoundedProbability::try_new(0.30).unwrap();
        let output = runtime.decide(CognitiveRequest {
            state: Some(state_for_pressure(GenerationId(4), 0.30)),
            nominations: vec![candidate],
            ..CognitiveRequest::default()
        });
        let plan = output.plan.unwrap();
        let report = CognitiveCore::materialize_unified_report(&plan);
        assert_eq!(runtime.status().rlcd_legacy_ignored, 1);
        if authority == 0.0 {
            assert!(
                plan.decisions.is_empty(),
                "generation cap remains authoritative"
            );
            assert_eq!(report.materialized_count(), 0);
        } else {
            assert_eq!(
                plan.decisions.len(),
                1,
                "legacy data cannot be a permanent veto"
            );
            assert_eq!(report.materialized_count(), 1);
            assert!(plan.terminals_account_for(1));
            assert!(plan.decisions[0].probability.get() >= SOFT_APPLY_PROBABILITY_FLOOR);
        }
        assert_eq!(runtime.learning().rlcd_summary().observations, 32);
        if authority == 0.5 {
            runtime.observe(measured_boost_episode(9000, 0.2)).unwrap();
            let mut candidate = boost_nomination();
            candidate.uncertainty = BoundedProbability::try_new(0.30).unwrap();
            let next = runtime.decide(CognitiveRequest {
                state: Some(state_for_pressure(GenerationId(4), 0.30)),
                nominations: vec![candidate],
                ..CognitiveRequest::default()
            });
            assert_eq!(
                next.plan.unwrap().decisions.len(),
                1,
                "fresh positive feedback must not revive the old global lockout"
            );
            assert_eq!(
                runtime.learning().rlcd_summary().observations,
                1,
                "a local observation does not certify the entire legacy aggregate"
            );
        }
    }
}

fn decide_boost(
    runtime: &mut CognitiveRuntime,
) -> apollo_engine::engine::unified_cognitive_heads::UnifiedPlan {
    let state = state_for_pressure(GenerationId(4), 0.30);
    let output = runtime.decide(CognitiveRequest {
        state: Some(state),
        nominations: vec![boost_nomination()],
        ..CognitiveRequest::default()
    });
    output.plan.expect("a scored boost has a plan")
}

#[test]
fn rlcd_scope_diagnostics_name_boundaries_and_fresh_learning_is_reusable() {
    use apollo_engine::engine::unified_cognitive_learning::{UnifiedLearner, UnifiedLearningState};
    let mut learning = UnifiedLearningState::default();
    for id in 1..=16 {
        UnifiedLearner
            .apply(&mut learning, measured_boost_episode(id, -0.2))
            .unwrap();
    }
    let generation =
        CognitiveGeneration::new(GenerationId(4), Some(GenerationId(0)), 1).with_learning(learning);
    let mut runtime =
        CognitiveRuntime::from_generation(CognitiveRollout::Active, generation).unwrap();
    let mut state = state_for_pressure(GenerationId(4), 0.30);
    state.identity.world.daemon_epoch += 1;
    state.identity.world.session_revision += 1;
    let mut candidate = boost_nomination();
    candidate.identity = state.identity;
    runtime.decide(CognitiveRequest {
        state: Some(state.clone()),
        nominations: vec![candidate.clone()],
        ..CognitiveRequest::default()
    });
    let lookup = serde_json::to_value(runtime.status().rlcd_lookup).unwrap();
    assert_eq!(
        lookup["scope"]["daemon_epoch"], 1,
        "the changed boot is hidden"
    );
    assert_eq!(
        lookup["scope"]["session"], 1,
        "concurrent boundaries must remain visible"
    );
    assert_eq!(runtime.status().rlcd_records_matched, 0);

    for id in 100..116 {
        let mut episode = measured_boost_episode(id, -0.2);
        episode.identity = state.identity;
        runtime.observe(episode).unwrap();
    }
    state.identity.world.revision += 1;
    candidate.identity = state.identity;
    runtime.decide(CognitiveRequest {
        state: Some(state),
        nominations: vec![candidate],
        ..CognitiveRequest::default()
    });
    assert_eq!(runtime.status().rlcd_lookup.ready, 1);
    assert_eq!(runtime.status().rlcd_mature_records_matched, 1);
    assert_eq!(runtime.status().rlcd_probability_capped, 1);
    assert_eq!(runtime.learning().rlcd_summary().observations, 16);
}

#[test]
fn calibrated_history_is_consulted_after_restart_without_accepting_foreign_learning() {
    use apollo_engine::engine::unified_cognitive_learning::{UnifiedLearner, UnifiedLearningState};
    let mut learning = UnifiedLearningState::default();
    for id in 1..=16 {
        let mut episode = measured_boost_episode(id, 0.3);
        episode.predicted_effectiveness = Some(0.85);
        episode.rlcd_feedback.as_mut().unwrap().effective = true;
        UnifiedLearner.apply(&mut learning, episode).unwrap();
    }
    let generation =
        CognitiveGeneration::new(GenerationId(4), Some(GenerationId(0)), 1).with_learning(learning);
    let mut runtime =
        CognitiveRuntime::from_generation(CognitiveRollout::Active, generation).unwrap();
    let mut state = state_for_pressure(GenerationId(4), 0.30);
    state.identity.world.daemon_epoch += 1;
    state.identity.world.process_revision += 1;
    let mut candidate = boost_nomination();
    candidate.identity = state.identity;
    runtime.decide(CognitiveRequest {
        state: Some(state.clone()),
        nominations: vec![candidate],
        ..CognitiveRequest::default()
    });
    assert_eq!(runtime.status().rlcd_records_matched, 1);
    assert_eq!(runtime.status().rlcd_lookup.ready, 1);

    let foreign = measured_boost_episode(200, 0.3);
    assert_eq!(
        runtime.observe(foreign),
        Err("learning-world-authority-mismatch")
    );
    assert_eq!(runtime.learning().rlcd_summary().observations, 16);
}

#[test]
fn rlcd_scope_diagnostics_rejected_handoffs_do_not_mutate_learning() {
    let generation = CognitiveGeneration::new(GenerationId(4), Some(GenerationId(0)), 1);
    let mut runtime =
        CognitiveRuntime::from_generation(CognitiveRollout::Active, generation).unwrap();
    decide_boost(&mut runtime);
    let before = runtime.checkpoint();
    for cause in 0..3 {
        let mut episode = measured_boost_episode(100 + cause, -0.2);
        let expected_error = match cause {
            0 => {
                episode.identity.generation.0 += 1;
                "learning-generation-mismatch"
            }
            1 => {
                episode.identity.world.daemon_epoch += 1;
                episode.identity.world.session_revision += 1;
                "learning-world-authority-mismatch"
            }
            _ => {
                episode.identity.world.revision += 1;
                "learning-world-authority-mismatch"
            }
        };
        assert_eq!(runtime.observe(episode), Err(expected_error));
        assert_eq!(runtime.checkpoint(), before);
    }
    let detail = runtime.status().learning_scope_rejected;
    assert_eq!(detail.total, 3);
    assert_eq!(detail.generation, 1);
    assert_eq!(detail.daemon_epoch, 1);
    assert_eq!(detail.session, 1);
    assert_eq!(detail.future_revision, 1);
    assert_eq!(detail.unknown, 0);
    assert_eq!(runtime.status().rlcd_lookup.scope_mismatch, 0);
    let fresh = measured_boost_episode(200, -0.2);
    runtime.observe(fresh.clone()).unwrap();
    let accepted = runtime.checkpoint();
    assert_eq!(runtime.observe(fresh), Err("duplicate-learning-episode"));
    assert_eq!(runtime.checkpoint(), accepted);
    assert_eq!(runtime.status().learning_scope_rejected, detail);
    let metrics = apollo_engine::engine::types::RuntimeMetrics {
        cognitive_learning_scope_rejected: detail,
        ..Default::default()
    };
    let mut json = serde_json::to_value(metrics).unwrap();
    let restored: apollo_engine::engine::types::RuntimeMetrics =
        serde_json::from_value(json.clone()).unwrap();
    assert_eq!(restored.cognitive_learning_scope_rejected, detail);
    json.as_object_mut()
        .unwrap()
        .remove("cognitive_learning_scope_rejected");
    let old: apollo_engine::engine::types::RuntimeMetrics = serde_json::from_value(json).unwrap();
    assert_eq!(old.cognitive_learning_scope_rejected.total, 0);
    assert_eq!(old.cognitive_learning_scope_rejected.schema_version, 0);
}

fn boost_nomination() -> ActionNomination {
    ActionNomination::try_new_scored(
        identity(),
        NominationSource::NativeTargeting,
        EvidenceOrigin::try_new(1, SignalFamily::Planning, ExpertId::Native, 1).unwrap(),
        UnifiedIntent::ProcessBoost(ProcessIntent {
            target: CognitiveProcessTarget::try_new(7, "Editor".into(), 8, 0).unwrap(),
            rationale: IntentRationale {
                reason: "interactive".into(),
                decision_reason: DecisionReason::InteractiveFocus,
            },
        }),
        ExpectedOutcome {
            objective: ActuatorObjective::Responsiveness,
            direction: OutcomeDirection::Improve,
            horizon_cycles: 5,
        },
        BoundedProbability::try_new(0.90).unwrap(),
        BoundedProbability::try_new(0.90).unwrap(),
        BoundedProbability::try_new(0.05).unwrap(),
        EvidenceTier::Bronze,
    )
    .unwrap()
}

fn measured_boost_episode(decision_id: u64, utility: f32) -> LearningEpisode {
    LearningEpisode {
        identity: identity(),
        decision_id: DecisionId(decision_id),
        proposed: UnifiedIntent::ProcessBoost(ProcessIntent {
            target: CognitiveProcessTarget::try_new(7, "Editor".into(), 8, 0).unwrap(),
            rationale: IntentRationale {
                reason: "interactive".into(),
                decision_reason: DecisionReason::InteractiveFocus,
            },
        }),
        gate: GateOutcome::Admitted,
        terminal_reason: String::new(),
        evidence: BoundedSupportSet::new(),
        tier: EvidenceTier::Gold,
        attribution: AttributionQuality::Local,
        effect: Some(MeasuredEffect {
            utility_delta: utility,
            confidence: 0.95,
        }),
        predicted_effectiveness: Some(0.99),
        rlcd_feedback: Some(RlcdOutcomeFeedback {
            objective: ActuatorObjective::Responsiveness,
            horizon_cycles: 5,
            pressure_before: 0.30,
            effective: utility > 0.0,
            utility,
            quality: 0.90,
        }),
        materialization_id: Some(1),
        admission_id: Some(2),
        execution_id: Some(3),
        execution_result: "applied".to_string(),
    }
}

fn measured_boost_episode_split(
    decision_id: u64,
    raw_delta: f32,
    apollo_utility: f32,
) -> LearningEpisode {
    let mut episode = measured_boost_episode(decision_id, apollo_utility);
    episode.effect = Some(MeasuredEffect {
        utility_delta: raw_delta,
        confidence: 0.95,
    });
    episode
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
            workload: RegionInput::fresh(vec![0.8]),
            memory: RegionInput::fresh(vec![0.8]),
            scheduling: RegionInput::fresh(vec![0.8]),
            visual: RegionInput::fresh(vec![0.8]),
            io_network: RegionInput::fresh(vec![0.8]),
            media: RegionInput::fresh(vec![0.8]),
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

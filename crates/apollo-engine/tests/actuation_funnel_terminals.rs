//! Terminal reasons between a typed nomination and materialization.
//!
//! A healthy host must be able to materialize a bridged Apply. A recommendation
//! that never becomes Apply must say why, and that reason must not be recorded
//! as a resource block.

use apollo_engine::engine::actuation_metrics::ActuationMetrics;
use apollo_engine::engine::audit_types::DecisionReason;
use apollo_engine::engine::capability_graph::CapabilityGraph;
use apollo_engine::engine::cognitive_contract::{
    ActionNomination, BoundedProbability, BoundedSupportSet, CognitiveIdentity,
    CognitiveProcessTarget, EvidenceOrigin, ExpectedOutcome, ExpertId, IntentRationale,
    KernelTuningIntent, NominationSource, OutcomeDirection, PrewarmIntent, ProcessIntent,
    SignalFamily, ThrottleIntent, UnifiedIntent,
};
use apollo_engine::engine::cognitive_generation::CognitiveGeneration;
use apollo_engine::engine::cognitive_model::{CognitiveCore, MaterializationDisposition};
use apollo_engine::engine::cognitive_runtime::{
    CognitiveRequest, CognitiveRollout, CognitiveRuntime,
};
use apollo_engine::engine::decision_ledger::{
    ActuatorDecisionEvent, ActuatorDecisionOutcome, CycleDecisionEvents, DecisionId,
};
use apollo_engine::engine::rsi::GenerationId;
use apollo_engine::engine::telemetry_medallion::{ActuatorObjective, EvidenceTier};
use apollo_engine::engine::unified_cognitive_heads::{
    DecisionRoute, FloorBinding, HeadFactors, UnifiedHeads, WithholdReason,
    DISRUPTIVE_APPLY_PROBABILITY_FLOOR,
};
use apollo_engine::engine::unified_cognitive_learning::{
    AttributionQuality, GateOutcome, LearningEpisode, MeasuredEffect, RlcdOutcomeFeedback,
};
use apollo_engine::engine::unified_cognitive_state::{
    LegacyCoreSignals, RegionInput, UnifiedState, UnifiedStateInputs,
};
use apollo_engine::engine::world_state::{FeatureStore, WorldIdentity, WorldStateSnapshot};

fn state() -> UnifiedState {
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
            generation: GenerationId(0),
            workload: RegionInput::fresh(vec![0.1]),
            memory: RegionInput::fresh(vec![0.27]),
            scheduling: RegionInput::fresh(vec![0.1]),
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

fn origin(group: u64) -> EvidenceOrigin {
    EvidenceOrigin::try_new(11, SignalFamily::Causal, ExpertId::Native, group).unwrap()
}

fn scored(
    state: &UnifiedState,
    source: NominationSource,
    intent: UnifiedIntent,
    probability: f32,
    group: u64,
) -> ActionNomination {
    let score = BoundedProbability::try_new(probability).unwrap();
    ActionNomination::try_new_scored(
        state.identity,
        source,
        origin(group),
        intent,
        ExpectedOutcome {
            objective: ActuatorObjective::Responsiveness,
            direction: OutcomeDirection::Improve,
            horizon_cycles: 2,
        },
        score,
        score,
        BoundedProbability::try_new(0.05).unwrap(),
        EvidenceTier::Gold,
    )
    .unwrap()
}

fn boost(state: &UnifiedState, pid: u32, probability: f32) -> ActionNomination {
    scored(
        state,
        NominationSource::NativeTargeting,
        UnifiedIntent::ProcessBoost(ProcessIntent {
            target: CognitiveProcessTarget::try_new(pid, format!("Editor{pid}"), 10, 0).unwrap(),
            rationale: IntentRationale {
                reason: "interactive".into(),
                decision_reason: DecisionReason::InteractiveFocus,
            },
        }),
        probability,
        100 + u64::from(pid),
    )
}

fn plan(
    state: &UnifiedState,
    nominations: Vec<ActionNomination>,
) -> apollo_engine::engine::unified_cognitive_heads::UnifiedPlan {
    UnifiedHeads::new().plan(state, HeadFactors::empty(), nominations)
}

#[test]
fn healthy_bridged_nomination_materializes_without_a_resource_block() {
    let state = state();
    let planned = plan(&state, vec![boost(&state, 12, 0.90)]);
    assert!(planned.terminals_account_for(1));
    assert_eq!(planned.decisions.len(), 1);
    assert!(planned.decisions[0].withhold.is_none());
    assert_eq!(planned.decisions[0].route, DecisionRoute::Apply);
    assert!(planned.recommendations.is_empty());

    let report = CognitiveCore::materialize_unified_report(&planned);
    assert!(report.reconciles(1));
    assert_eq!(report.materialized_count(), 1);
    assert_eq!(report.root_action_count(), 1);
    assert_eq!(report.count(MaterializationDisposition::Materialized), 1);
    let bridge = report.bridge_resolution();
    assert_eq!(bridge.attempted, 1);
    assert_eq!(bridge.resolved, 1);
    assert_eq!(bridge.failed, 0);
    assert!(bridge.conserves(1));

    let mut metrics = ActuationMetrics::default();
    metrics.record_cycle(1, &CycleDecisionEvents::default());
    assert_eq!(metrics.blocked_by_reason.resource_gate, 0);
    assert_eq!(metrics.blocked, 0);
}

#[test]
fn bridge_resolution_counts_every_apply_once_even_on_projection_failure() {
    let state = state();
    let mut planned = plan(&state, vec![boost(&state, 13, 0.90)]);
    planned.decisions[0].intent = UnifiedIntent::NetworkPolicy(
        apollo_engine::engine::cognitive_contract::NetworkPolicyIntent {
            policy:
                apollo_engine::engine::cognitive_contract::NetworkPolicyKind::BackgroundTransfer,
            ttl_cycles: 2,
        },
    );

    let report = CognitiveCore::materialize_unified_report(&planned);
    let bridge = report.bridge_resolution();
    assert_eq!(bridge.attempted, 1);
    assert_eq!(bridge.resolved, 0);
    assert_eq!(bridge.failed, 1);
    assert!(bridge.conserves(1));
}

#[test]
fn unified_root_admission_conserves_only_materialized_root_actions() {
    let state = state();
    let planned = plan(
        &state,
        vec![boost(&state, 21, 0.90), boost(&state, 22, 0.90)],
    );
    let report = CognitiveCore::materialize_unified_report(&planned);
    assert_eq!(report.actions.len(), 2);
    let blocked = vec![(report.actions[1].clone(), "safety:protected")];

    let admission = apollo_engine::engine::cognitive_model::account_unified_admission(
        &report.actions,
        &report.actions[..1],
        &blocked,
    );

    assert_eq!(admission.input, 2);
    assert_eq!(admission.admitted, 1);
    assert_eq!(admission.blocked, 1);
    assert_eq!(admission.unattributed, 0);
    assert_eq!(admission.blocked_unknown, 0);
    assert!(admission.unknown_reason.is_none());
    assert_eq!(admission.classes.safety, 1);
    assert_eq!(admission.classes.total(), 1);
    assert!(admission.conserves());
}

#[test]
fn admission_keeps_an_unknown_block_reason_and_does_not_admit_it() {
    use apollo_engine::engine::cognitive_model::{classify_admission_block, AdmissionBlockClass};

    let state = state();
    let planned = plan(
        &state,
        vec![boost(&state, 41, 0.90), boost(&state, 42, 0.90)],
    );
    let report = CognitiveCore::materialize_unified_report(&planned);
    assert_eq!(report.actions.len(), 2);
    let blocked = vec![
        (report.actions[0].clone(), "safety:protected-process"),
        (report.actions[1].clone(), "not-a-known-gate"),
    ];
    let admission = apollo_engine::engine::cognitive_model::account_unified_admission(
        &report.actions,
        &[],
        &blocked,
    );
    assert_eq!(
        classify_admission_block("safety:protected-process"),
        AdmissionBlockClass::Safety
    );
    assert_eq!(
        classify_admission_block("budget:minute-cap"),
        AdmissionBlockClass::RateLimit
    );
    assert_eq!(
        classify_admission_block("budget:per-cycle-family-cap"),
        AdmissionBlockClass::Concurrency
    );
    assert_eq!(
        classify_admission_block("stale-proposal:process-identity"),
        AdmissionBlockClass::Stale
    );
    assert_eq!(admission.input, 2);
    assert_eq!(admission.admitted, 0);
    assert_eq!(admission.blocked, 2);
    assert_eq!(admission.blocked_unknown, 1);
    assert_eq!(admission.unknown_reason, Some("not-a-known-gate"));
    assert_eq!(admission.unattributed, 0);
    assert_eq!(admission.classes.safety, 1);
    assert_eq!(admission.classes.unknown, 1);
    assert_eq!(admission.classes.total(), 2);
    assert_eq!(
        classify_admission_block("CognitiveRuntime did not admit this exact Markov prewarm"),
        AdmissionBlockClass::Authority
    );
    assert_eq!(
        classify_admission_block("process identity changed before prewarm execution"),
        AdmissionBlockClass::Stale
    );
    assert!(admission.conserves());
}

#[test]
fn side_bridge_admission_names_a_terminal_for_every_materialized_bridge() {
    use apollo_engine::engine::cognitive_model::{
        account_side_bridge_admission, AdmissionBlockClass,
    };

    let (admitted, blocked) = account_side_bridge_admission(1, 1, None);
    assert_eq!(admitted, 1);
    assert_eq!(blocked.total(), 0);

    let (admitted, blocked) =
        account_side_bridge_admission(1, 0, Some(AdmissionBlockClass::Authority));
    assert_eq!(admitted, 0);
    assert_eq!(blocked.authority, 1);
    assert_eq!(blocked.total(), 1);

    let (admitted, blocked) = account_side_bridge_admission(2, 1, None);
    assert_eq!(admitted, 1);
    assert_eq!(blocked.concurrency, 1);
    assert_eq!(admitted + blocked.total(), 2);

    let (admitted, blocked) = account_side_bridge_admission(2, 0, None);
    assert_eq!(admitted, 0);
    assert_eq!(blocked.stale, 2);

    let (admitted, blocked) = account_side_bridge_admission(0, 1, None);
    assert_eq!(admitted, 0);
    assert_eq!(blocked.total(), 0);
}

#[test]
fn cognitive_receipts_are_counted_separately_from_global_mechanical_receipts() {
    let state = state();
    let planned = plan(&state, vec![boost(&state, 31, 0.90)]);
    let decision = &planned.decisions[0];
    let context =
        apollo_engine::engine::cognitive_contract::CognitiveDecisionContext::try_new_scored(
            planned.identity,
            decision.intent.clone(),
            decision.support.clone(),
            decision.expected.clone(),
            decision.producer_probability,
            decision.producer_confidence,
        )
        .unwrap();
    let mut events = CycleDecisionEvents::default();
    events.push(
        ActuatorDecisionEvent::local(
            "boost:31",
            "Editor31",
            1,
            ActuatorDecisionOutcome::Applied,
            "unified-core",
            "applied",
        )
        .with_cognitive_context(context),
    );

    let mut metrics = ActuationMetrics::default();
    metrics.record_cycle(1, &events);
    assert_eq!(metrics.cognitive_receipts.applied, 1);
    assert_eq!(metrics.cognitive_receipts.failed, 0);
}

#[test]
fn measured_pressure_is_not_the_umbrella_resource_gate() {
    let mut events = CycleDecisionEvents::default();
    let mut blocked = ActuatorDecisionEvent::local(
        "markov_prewarm:cache",
        "Editor",
        1,
        ActuatorDecisionOutcome::Blocked,
        "markov",
        "resource-pressure",
    );
    blocked.detail = "resource-pressure".into();
    events.push(blocked);
    let mut metrics = ActuationMetrics::default();
    metrics.record_cycle(1, &events);
    assert_eq!(metrics.blocked_by_reason.pressure, 1);
    assert_eq!(metrics.blocked_by_reason.resource_gate, 0);
    assert_eq!(metrics.last_skip, "Bloqueo: resource-pressure");
}

#[test]
fn generic_legacy_resource_gate_is_not_counted_as_a_measured_resource_cause() {
    let mut events = CycleDecisionEvents::default();
    events.push(ActuatorDecisionEvent::local(
        "markov_prewarm:cache",
        "Editor",
        1,
        ActuatorDecisionOutcome::Blocked,
        "markov",
        "resource-gate",
    ));
    let mut metrics = ActuationMetrics::default();
    metrics.record_cycle(1, &events);

    assert_eq!(metrics.blocked_by_reason.resource_gate, 0);
    assert_eq!(metrics.blocked_by_reason.pressure, 0);
    assert_eq!(metrics.blocked_by_reason.resource_unknown, 0);
    assert_eq!(metrics.blocked_by_reason.legacy_resource_gate, 1);
}

#[test]
fn old_umbrella_resource_gate_counter_migrates_without_losing_history() {
    let mut metrics: ActuationMetrics =
        serde_json::from_str(r#"{"schema_version":3,"blocked_by_reason":{"resource_gate":7}}"#)
            .unwrap();
    metrics.record_cycle(1, &CycleDecisionEvents::default());
    let persisted = serde_json::to_value(metrics).unwrap();
    let reasons = persisted
        .get("blocked_by_reason")
        .expect("serialized block reasons");

    assert_eq!(reasons["resource_gate"], 0);
    assert_eq!(reasons["legacy_resource_gate"], 7);
    assert_eq!(persisted["schema_version"], 4);
}

#[test]
fn stale_resource_telemetry_remains_distinct_from_measured_pressure() {
    let mut events = CycleDecisionEvents::default();
    events.push(ActuatorDecisionEvent::local(
        "markov_prewarm:cache",
        "Editor",
        1,
        ActuatorDecisionOutcome::Blocked,
        "markov",
        "resource-unknown",
    ));
    let mut metrics = ActuationMetrics::default();
    metrics.record_cycle(1, &events);

    assert_eq!(metrics.blocked_by_reason.resource_unknown, 1);
    assert_eq!(metrics.blocked_by_reason.pressure, 0);
    assert_eq!(metrics.blocked_by_reason.resource_gate, 0);
}

#[test]
fn explicit_pressure_cause_wins_over_legacy_gate_prefix() {
    let mut events = CycleDecisionEvents::default();
    events.push(ActuatorDecisionEvent::local(
        "memory:relief",
        "host",
        1,
        ActuatorDecisionOutcome::Blocked,
        "resource-policy",
        "resource-gate: pressure threshold exceeded",
    ));
    let mut metrics = ActuationMetrics::default();
    metrics.record_cycle(1, &events);

    assert_eq!(metrics.blocked_by_reason.pressure, 1);
    assert_eq!(metrics.blocked_by_reason.legacy_resource_gate, 0);
}

#[test]
fn missing_bridge_is_not_a_resource_block() {
    let state = state();
    let nomination = scored(
        &state,
        NominationSource::NativeTargeting,
        UnifiedIntent::Prewarm(PrewarmIntent {
            application_class: "editor".into(),
            target: Some(CognitiveProcessTarget::try_new(12, "Editor".into(), 10, 0).unwrap()),
            ttl_cycles: 2,
        }),
        0.95,
        200,
    );
    let planned = plan(&state, vec![nomination]);
    assert!(planned.terminals_account_for(1));
    assert!(planned.decisions.is_empty());
    assert_eq!(
        planned.recommendations[0].withhold,
        Some(WithholdReason::NoBridge)
    );
    assert!(CognitiveCore::materialize_unified(&planned).is_empty());

    let mut metrics = ActuationMetrics::default();
    metrics.record_cycle(1, &CycleDecisionEvents::default());
    assert_eq!(metrics.blocked_by_reason.resource_gate, 0);
    assert_eq!(metrics.blocked, 0);
}

#[test]
fn unsupported_family_is_its_own_terminal() {
    let state = state();
    let nomination = scored(
        &state,
        NominationSource::SysctlGovernor,
        UnifiedIntent::NetworkPolicy(
            apollo_engine::engine::cognitive_contract::NetworkPolicyIntent {
                policy:
                    apollo_engine::engine::cognitive_contract::NetworkPolicyKind::BackgroundTransfer,
                ttl_cycles: 2,
            },
        ),
        0.95,
        201,
    );
    let planned = plan(&state, vec![nomination]);
    assert!(planned.terminals_account_for(1));
    assert_eq!(
        planned.recommendations[0].withhold,
        Some(WithholdReason::UnsupportedFamily)
    );
    assert!(planned.decisions.is_empty());
}

#[test]
fn hosted_root_families_project_without_lowering_floors() {
    let state = state();
    let unfreeze = scored(
        &state,
        NominationSource::NativeTargeting,
        UnifiedIntent::ProcessUnfreeze(process_intent(44)),
        0.80,
        440,
    );
    let planned = plan(&state, vec![unfreeze]);
    assert_eq!(planned.decisions.len(), 1);
    let report = CognitiveCore::materialize_unified_report(&planned);
    assert_eq!(report.materialized_count(), 1);
    assert!(matches!(
        report.actions[0],
        apollo_engine::engine::types::RootAction::UnfreezeProcess { pid: 44, .. }
    ));

    let kernel = scored(
        &state,
        NominationSource::SysctlGovernor,
        UnifiedIntent::KernelTuning(KernelTuningIntent {
            key: "kern.maxfiles".into(),
            value: "1024".into(),
            rationale: IntentRationale {
                reason: "catalog".into(),
                decision_reason: DecisionReason::PressureContext,
            },
        }),
        0.80,
        441,
    );
    let planned = plan(&state, vec![kernel]);
    assert_eq!(planned.decisions.len(), 1);
    let report = CognitiveCore::materialize_unified_report(&planned);
    assert!(matches!(
        report.actions[0],
        apollo_engine::engine::types::RootAction::SetSysctl(_)
    ));

    let quiet = scored(
        &state,
        NominationSource::NativeTargeting,
        UnifiedIntent::Spotlight(apollo_engine::engine::cognitive_contract::SpotlightIntent {
            enabled: false,
            rationale: IntentRationale {
                reason: "idle".into(),
                decision_reason: DecisionReason::PressureContext,
            },
        }),
        0.70,
        442,
    );
    let planned = plan(&state, vec![quiet]);
    assert!(planned.decisions.is_empty());
    assert_eq!(
        planned.recommendations[0].withhold,
        Some(WithholdReason::BelowApplyFloor)
    );
    assert_eq!(DISRUPTIVE_APPLY_PROBABILITY_FLOOR, 0.75);
}

#[test]
fn stale_identity_is_a_terminal_and_not_a_recommendation() {
    let state = state();
    let mut nomination = boost(&state, 12, 0.90);
    nomination.identity.generation = GenerationId(99);
    let planned = plan(&state, vec![nomination]);
    assert!(planned.terminals_account_for(1));
    assert_eq!(planned.stale_targets, 1);
    assert!(planned.decisions.is_empty());
    assert!(planned.recommendations.is_empty());
}

#[test]
fn execution_failure_does_not_become_an_applied_effect() {
    let mut events = CycleDecisionEvents::default();
    events.push(ActuatorDecisionEvent::local(
        "boost:editor",
        "Editor:pid:12",
        1,
        ActuatorDecisionOutcome::Failed,
        "execute",
        "jetsam apply failed: host rejected the band",
    ));
    let mut metrics = ActuationMetrics::default();
    metrics.record_cycle(1, &events);
    assert_eq!(metrics.failed_execution, 1);
    assert_eq!(metrics.applied, 0);
    assert_eq!(metrics.failed_retryability.unknown, 0);
    assert_eq!(metrics.failed_by_reason.execution, 1);
    assert!(!metrics.last_execution_failure.post_observation_available);
    assert!(!metrics.last_execution_failure.rollback_available);
}

#[test]
fn nomination_terminals_conserve_every_input() {
    let state = state();
    let mut second = boost(&state, 13, 0.55);
    second.origin = origin(101);
    let mut third = boost(&state, 14, 0.90);
    third.origin = origin(102);
    third.identity.generation = GenerationId(99);
    let nominations = vec![boost(&state, 12, 0.90), second, third];
    let count = nominations.len();
    let planned = plan(&state, nominations);
    assert!(planned.terminals_account_for(count));
    assert_eq!(planned.decisions.len(), 1);
    assert_eq!(planned.recommendations.len(), 1);
    assert_eq!(
        planned.recommendations[0].withhold,
        Some(WithholdReason::BelowApplyFloor)
    );
    assert_eq!(planned.stale_targets, 1);
}

#[test]
fn restore_does_not_promote_a_below_floor_recommendation() {
    let generation = CognitiveGeneration::new(GenerationId(0), None, 1);
    let mut runtime =
        CognitiveRuntime::from_generation(CognitiveRollout::Active, generation.clone()).unwrap();
    let state = state();
    let output = runtime.decide(apollo_engine::engine::cognitive_runtime::CognitiveRequest {
        state: Some(state.clone()),
        nominations: vec![boost(&state, 12, 0.55)],
        ..apollo_engine::engine::cognitive_runtime::CognitiveRequest::default()
    });
    assert!(output.may_materialize);
    let before = output.plan.unwrap();
    assert!(before.decisions.is_empty());
    assert_eq!(
        before.recommendations[0].withhold,
        Some(WithholdReason::BelowApplyFloor)
    );

    let checkpoint = runtime.checkpoint();
    let mut restored =
        CognitiveRuntime::restore(CognitiveRollout::Active, generation, Some(checkpoint)).unwrap();
    let again = restored.decide(apollo_engine::engine::cognitive_runtime::CognitiveRequest {
        state: Some(state.clone()),
        nominations: vec![boost(&state, 12, 0.55)],
        ..apollo_engine::engine::cognitive_runtime::CognitiveRequest::default()
    });
    let plan = again.plan.unwrap();
    assert!(plan.decisions.is_empty());
    assert_eq!(
        plan.recommendations[0].withhold,
        Some(WithholdReason::BelowApplyFloor)
    );
    assert!(CognitiveCore::materialize_unified(&plan).is_empty());

    let admitted = restored.decide(apollo_engine::engine::cognitive_runtime::CognitiveRequest {
        state: Some(state.clone()),
        nominations: vec![boost(&state, 15, 0.90)],
        ..apollo_engine::engine::cognitive_runtime::CognitiveRequest::default()
    });
    let plan = admitted.plan.unwrap();
    assert_eq!(plan.decisions.len(), 1);
    assert!(admitted.may_materialize);
    assert_eq!(
        CognitiveCore::materialize_unified_report(&plan).materialized_count(),
        1
    );
}

fn legacy_prior(state: &UnifiedState, intent: UnifiedIntent, group: u64) -> ActionNomination {
    ActionNomination::try_new(
        state.identity,
        NominationSource::NativeTargeting,
        origin(group),
        intent,
        ExpectedOutcome {
            objective: ActuatorObjective::PressureRelief,
            direction: OutcomeDirection::Improve,
            horizon_cycles: 2,
        },
        BoundedProbability::try_new(0.30).unwrap(),
        EvidenceTier::Bronze,
    )
    .unwrap()
}

fn process_intent(pid: u32) -> ProcessIntent {
    ProcessIntent {
        target: CognitiveProcessTarget::try_new(pid, format!("Editor{pid}"), 10, 0).unwrap(),
        rationale: IntentRationale {
            reason: "interactive".into(),
            decision_reason: DecisionReason::InteractiveFocus,
        },
    }
}

fn state_with_stale_scheduling() -> UnifiedState {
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
            generation: GenerationId(0),
            workload: RegionInput::fresh(vec![0.1]),
            memory: RegionInput::fresh(vec![0.27]),
            scheduling: RegionInput::stale(vec![0.1]),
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

#[test]
fn apply_floor_gap_names_the_binding_constraint_without_moving_floors() {
    let fresh = state();

    // Legacy prior is 1 - 0.30 = 0.70. The soft floor stays 0.60, so a fresh
    // bridged boost still Applies. The disruptive floor stays 0.75, so the
    // same prior is 6.7% short and remains a recommendation.
    let soft = plan(
        &fresh,
        vec![legacy_prior(
            &fresh,
            UnifiedIntent::ProcessBoost(process_intent(31)),
            31,
        )],
    );
    assert_eq!(soft.decisions.len(), 1);
    assert!(soft.decisions[0].withhold.is_none());
    assert_eq!(soft.floor_gap.binding_total(), 0);
    assert_eq!(
        CognitiveCore::materialize_unified_report(&soft).materialized_count(),
        1
    );

    let disruptive = plan(
        &fresh,
        vec![legacy_prior(
            &fresh,
            UnifiedIntent::ProcessFreeze(process_intent(32)),
            32,
        )],
    );
    assert!(disruptive.decisions.is_empty());
    assert_eq!(
        disruptive.recommendations[0].floor_binding,
        Some(FloorBinding::ProducerBelowFloor)
    );
    assert_eq!(disruptive.floor_gap.producer, 1);
    assert_eq!(disruptive.floor_gap.distance_neg_10_to_zero, 1);
    assert_eq!(disruptive.floor_gap.family_freeze, 1);
    assert_eq!(disruptive.floor_gap.family_total(), 1);
    assert_eq!(disruptive.floor_gap.score_70, 1);
    let observed = disruptive.recommendations[0].probability.get();
    assert!((observed - 0.70).abs() < 1.0e-4, "{observed}");
    assert_eq!(
        disruptive.floor_gap.binding_total(),
        disruptive.floor_gap.distance_total()
    );
    assert!(CognitiveCore::materialize_unified(&disruptive).is_empty());

    // The same freeze family Applies once the producer clears 0.75. The floor
    // does not move; the bronze prior is what keeps the legacy freeze out.
    let evidenced = plan(
        &fresh,
        vec![scored(
            &fresh,
            NominationSource::NativeTargeting,
            UnifiedIntent::ProcessFreeze(process_intent(36)),
            0.80,
            36,
        )],
    );
    assert_eq!(evidenced.decisions.len(), 1);
    assert!(evidenced.decisions[0].withhold.is_none());
    assert_eq!(evidenced.floor_gap.family_freeze, 0);

    // Stale scheduling is uncertainty 0.50. At the default authority 0.50 the
    // estimate caps at 1 - 0.50 * (1.5 - 0.50) = 0.50, 16.7% under 0.60.
    let stale = state_with_stale_scheduling();
    let uncertain = plan(&stale, vec![boost(&stale, 33, 0.90)]);
    assert!(uncertain.decisions.is_empty());
    assert_eq!(
        uncertain.recommendations[0].floor_binding,
        Some(FloorBinding::UncertaintyCap)
    );
    assert_eq!(uncertain.floor_gap.uncertainty, 1);
    assert_eq!(uncertain.floor_gap.distance_neg_20_to_neg_10, 1);

    // A calibration ceiling of 0.50 on a 0.90 producer is the same distance,
    // but the cause is the ceiling, not the sensors.
    let mut calibrated_nomination = boost(&fresh, 34, 0.90);
    calibrated_nomination.probability = BoundedProbability::try_new(0.50).unwrap();
    calibrated_nomination.confidence = BoundedProbability::try_new(0.50).unwrap();
    let calibrated = plan(&fresh, vec![calibrated_nomination]);
    assert_eq!(
        calibrated.recommendations[0].floor_binding,
        Some(FloorBinding::CalibrationCap)
    );
    assert_eq!(calibrated.floor_gap.calibration, 1);
    assert_eq!(calibrated.floor_gap.distance_neg_20_to_neg_10, 1);

    // Nomination uncertainty 0.41 with fresh sensors and authority 0.50 caps
    // at 0.59. The state did not raise uncertainty, so the binding is authority.
    let mut weak_authority = boost(&fresh, 35, 0.90);
    weak_authority.uncertainty = BoundedProbability::try_new(0.41).unwrap();
    let authority = plan(&fresh, vec![weak_authority]);
    assert_eq!(
        authority.recommendations[0].floor_binding,
        Some(FloorBinding::AuthorityCap)
    );
    assert_eq!(authority.floor_gap.authority, 1);
    assert_eq!(authority.floor_gap.distance_neg_10_to_zero, 1);

    let generation = CognitiveGeneration::new(GenerationId(0), None, 1);
    let mut runtime =
        CognitiveRuntime::from_generation(CognitiveRollout::Active, generation).unwrap();
    let output = runtime.decide(apollo_engine::engine::cognitive_runtime::CognitiveRequest {
        state: Some(fresh.clone()),
        nominations: vec![legacy_prior(
            &fresh,
            UnifiedIntent::ProcessFreeze(process_intent(36)),
            36,
        )],
        ..apollo_engine::engine::cognitive_runtime::CognitiveRequest::default()
    });
    assert_eq!(output.status.recommend_below_apply_floor, 1);
    assert_eq!(output.status.apply_floor_gap.producer, 1);
    assert_eq!(output.status.apply_floor_gap.family_freeze, 1);
    assert_eq!(output.status.apply_floor_gap.score_70, 1);
    assert_eq!(output.status.apply_floor_gap.distance_neg_10_to_zero, 1);
    assert_eq!(
        output.status.apply_floor_gap.binding_total(),
        output.status.apply_floor_gap.distance_total()
    );
}

fn named_terminal(
    breakdown: &apollo_engine::engine::cognitive_model::MaterializationTerminalBreakdown,
    disposition: MaterializationDisposition,
) -> u64 {
    match disposition {
        MaterializationDisposition::Duplicate => breakdown.duplicate,
        MaterializationDisposition::Stale => breakdown.stale,
        MaterializationDisposition::InvalidPrecondition => breakdown.invalid_precondition,
        MaterializationDisposition::Unsupported => breakdown.unsupported,
        MaterializationDisposition::PolicyBlock => breakdown.policy_block,
        MaterializationDisposition::MaterializationError => breakdown.materialization_error,
        MaterializationDisposition::Expired => breakdown.expired,
        MaterializationDisposition::Other => breakdown.other,
        MaterializationDisposition::Materialized => breakdown.materialized,
        MaterializationDisposition::Equivalent => breakdown.equivalent,
        MaterializationDisposition::AlreadySatisfied => breakdown.already_satisfied,
        MaterializationDisposition::Cooldown => breakdown.cooldown,
        MaterializationDisposition::ResourceUnavailable => breakdown.resource_unavailable,
        MaterializationDisposition::InsufficientEvidence => breakdown.insufficient_evidence,
        MaterializationDisposition::BudgetBlock => breakdown.budget_block,
    }
}

fn assert_terminal_without_action(
    report: &apollo_engine::engine::cognitive_model::UnifiedMaterializationReport,
    disposition: MaterializationDisposition,
) {
    assert!(report.reconciles(1), "{report:?}");
    assert_eq!(report.outcomes[0].terminal_reason, disposition.as_str());
    assert_eq!(report.outcomes[0].decision_index, 0);
    assert_ne!(report.outcomes[0].materialization_id, 0);
    assert_eq!(report.count(disposition), 1);
    assert!(report.actions.is_empty());
    let bridge = report.bridge_resolution();
    assert!(bridge.conserves(1));
    assert_eq!(bridge.resolved, 0);
    assert_eq!(bridge.failed, 1);
    let breakdown = report.terminal_breakdown();
    assert!(breakdown.accounts(1), "{breakdown:?}");
    assert_eq!(breakdown.materialized, 0);
    assert_eq!(breakdown.terminal_failure(), 1);
    assert_eq!(breakdown.unclassified, 0);
    assert_eq!(named_terminal(&breakdown, disposition), 1);
}

#[test]
fn every_materialization_disposition_has_its_own_counter() {
    use apollo_engine::engine::cognitive_model::{
        MaterializationOutcome, UnifiedMaterializationReport,
    };

    let state = state();
    let planned = plan(&state, vec![boost(&state, 41, 0.90)]);
    let intent = planned.decisions[0].intent.clone();
    let dispositions = [
        MaterializationDisposition::Equivalent,
        MaterializationDisposition::AlreadySatisfied,
        MaterializationDisposition::Cooldown,
        MaterializationDisposition::ResourceUnavailable,
        MaterializationDisposition::InsufficientEvidence,
        MaterializationDisposition::BudgetBlock,
    ];
    let report = UnifiedMaterializationReport {
        actions: Vec::new(),
        outcomes: dispositions
            .into_iter()
            .enumerate()
            .map(|(index, disposition)| MaterializationOutcome {
                intent: intent.clone(),
                disposition,
                decision_index: index as u32,
                materialization_id: index as u64 + 1,
                input_revision: planned.identity.world.revision,
                observed_revision: planned.identity.world.revision,
                family: "boost",
                terminal_reason: disposition.as_str(),
            })
            .collect(),
    };
    let breakdown = report.terminal_breakdown();
    assert_eq!(breakdown.unclassified, 0);
    assert!(breakdown.accounts(dispositions.len() as u64));
    assert_eq!(breakdown.terminal_failure(), dispositions.len() as u64);
    for disposition in dispositions {
        assert_eq!(
            named_terminal(&breakdown, disposition),
            1,
            "{disposition:?}"
        );
    }
}

#[test]
fn materialization_gives_every_apply_one_terminal_and_emits_only_a_commit() {
    let state = state();
    let planned = plan(&state, vec![boost(&state, 41, 0.90)]);
    assert_eq!(planned.decisions.len(), 1);
    let committed = CognitiveCore::materialize_unified_report(&planned);
    assert!(committed.reconciles(1));
    assert_eq!(committed.count(MaterializationDisposition::Materialized), 1);
    assert_eq!(committed.actions.len(), 1);
    assert!(committed.bridge_resolution().conserves(1));
    let committed_breakdown = committed.terminal_breakdown();
    assert!(committed_breakdown.accounts(1));
    assert_eq!(committed_breakdown.materialized, 1);
    assert_eq!(committed_breakdown.terminal_failure(), 0);
    assert_eq!(committed_breakdown.unclassified, 0);
    let committed_outcome = &committed.outcomes[0];
    assert_eq!(committed_outcome.decision_index, 0);
    assert_eq!(committed_outcome.family, "boost");
    assert_eq!(committed_outcome.terminal_reason, "materialized");
    assert_ne!(committed_outcome.materialization_id, 0);
    assert_eq!(
        committed_outcome.input_revision,
        planned.identity.world.revision
    );
    assert_eq!(
        committed_outcome.observed_revision,
        planned.identity.world.revision
    );

    let mut policy = planned.identity;
    policy.world.capability_revision = policy.world.capability_revision.saturating_add(1);
    assert_terminal_without_action(
        &CognitiveCore::materialize_unified_report_at(&planned, policy, false),
        MaterializationDisposition::PolicyBlock,
    );

    let mut safety = planned.identity;
    safety.world.thermal_revision = safety.world.thermal_revision.saturating_add(1);
    assert_terminal_without_action(
        &CognitiveCore::materialize_unified_report_at(&planned, safety, false),
        MaterializationDisposition::InvalidPrecondition,
    );

    let mut disabled = planned.identity;
    disabled.world.kill_switch = true;
    assert_terminal_without_action(
        &CognitiveCore::materialize_unified_report_at(&planned, disabled, false),
        MaterializationDisposition::InvalidPrecondition,
    );

    let mut sleeping = planned.identity;
    sleeping.world.sleeping = true;
    assert_terminal_without_action(
        &CognitiveCore::materialize_unified_report_at(&planned, sleeping, false),
        MaterializationDisposition::InvalidPrecondition,
    );

    let mut moved = planned.identity;
    moved.world.revision = moved.world.revision.saturating_add(1);
    assert_terminal_without_action(
        &CognitiveCore::materialize_unified_report_at(&planned, moved, false),
        MaterializationDisposition::Stale,
    );

    assert_terminal_without_action(
        &CognitiveCore::materialize_unified_report_at(&planned, planned.identity, true),
        MaterializationDisposition::Expired,
    );

    let decision = planned.decisions[0].clone();
    let mut duplicated = planned.clone();
    duplicated.decisions = vec![decision.clone(), decision];
    let duplicate = CognitiveCore::materialize_unified_report(&duplicated);
    assert!(duplicate.reconciles(2));
    assert_eq!(duplicate.count(MaterializationDisposition::Materialized), 1);
    assert_eq!(duplicate.count(MaterializationDisposition::Duplicate), 1);
    assert_eq!(duplicate.actions.len(), 1);
    assert!(duplicate.bridge_resolution().conserves(2));
    let duplicate_breakdown = duplicate.terminal_breakdown();
    assert!(duplicate_breakdown.accounts(2), "{duplicate_breakdown:?}");
    assert_eq!(duplicate_breakdown.materialized, 1);
    assert_eq!(duplicate_breakdown.duplicate, 1);
    assert_eq!(duplicate_breakdown.terminal_failure(), 1);
    assert_eq!(duplicate_breakdown.unclassified, 0);
    assert_ne!(
        duplicate.outcomes[0].materialization_id,
        duplicate.outcomes[1].materialization_id
    );
    assert_eq!(duplicate.outcomes[1].terminal_reason, "duplicate");
    assert_eq!(duplicate.outcomes[1].decision_index, 1);

    let mut invalid = planned.clone();
    match &mut invalid.decisions[0].intent {
        UnifiedIntent::ProcessBoost(process) => process.target.pid = 0,
        other => panic!("expected a boost, got {other:?}"),
    }
    assert_terminal_without_action(
        &CognitiveCore::materialize_unified_report(&invalid),
        MaterializationDisposition::InvalidPrecondition,
    );

    let mut unsupported = planned.clone();
    unsupported.decisions[0].intent = UnifiedIntent::NetworkPolicy(
        apollo_engine::engine::cognitive_contract::NetworkPolicyIntent {
            policy:
                apollo_engine::engine::cognitive_contract::NetworkPolicyKind::BackgroundTransfer,
            ttl_cycles: 2,
        },
    );
    assert_terminal_without_action(
        &CognitiveCore::materialize_unified_report(&unsupported),
        MaterializationDisposition::Unsupported,
    );
}

fn measured_episode(
    identity: apollo_engine::engine::cognitive_contract::CognitiveIdentity,
    intent: UnifiedIntent,
    id: u64,
    utility: f32,
    gate: GateOutcome,
    with_feedback: bool,
) -> LearningEpisode {
    LearningEpisode {
        identity,
        decision_id: DecisionId(id),
        proposed: intent,
        gate,
        terminal_reason: if gate == GateOutcome::Failed {
            "SIGSTOP failed".into()
        } else {
            "measured".into()
        },
        evidence: BoundedSupportSet::new(),
        tier: EvidenceTier::Gold,
        attribution: AttributionQuality::Local,
        effect: Some(MeasuredEffect {
            utility_delta: utility,
            confidence: 0.8,
        }),
        predicted_effectiveness: Some(0.90),
        rlcd_feedback: with_feedback.then_some(RlcdOutcomeFeedback {
            objective: ActuatorObjective::Responsiveness,
            horizon_cycles: 2,
            pressure_before: 0.35,
            effective: utility > 0.0,
            utility,
            quality: 0.8,
        }),
        materialization_id: None,
        admission_id: None,
        execution_id: None,
        execution_result: String::new(),
    }
}

#[test]
fn replay_separates_execution_success_from_signed_effect_and_survives_restore() {
    let state = state();
    let generation = CognitiveGeneration::new(GenerationId(0), None, 1);
    let mut runtime =
        CognitiveRuntime::from_generation(CognitiveRollout::Active, generation.clone()).unwrap();
    let output = runtime.decide(apollo_engine::engine::cognitive_runtime::CognitiveRequest {
        state: Some(state.clone()),
        nominations: vec![boost(&state, 51, 0.90)],
        ..apollo_engine::engine::cognitive_runtime::CognitiveRequest::default()
    });
    let planned = output.plan.expect("fresh boost plans");
    assert_eq!(planned.decisions.len(), 1);
    assert!(planned.decisions[0].withhold.is_none());
    let report = CognitiveCore::materialize_unified_report(&planned);
    assert_eq!(report.count(MaterializationDisposition::Materialized), 1);
    let admission = apollo_engine::engine::cognitive_model::account_unified_admission(
        &report.actions,
        &report.actions,
        &[],
    );
    assert_eq!(admission.admitted, 1);
    assert_eq!(admission.blocked, 0);
    assert!(admission.conserves());

    let mut events = CycleDecisionEvents::default();
    events.push(ActuatorDecisionEvent::local(
        "boost:51",
        "Editor51",
        1,
        ActuatorDecisionOutcome::Applied,
        "unified-core",
        "applied",
    ));
    let mut metrics = ActuationMetrics::default();
    metrics.record_cycle(1, &events);
    assert_eq!(metrics.applied, 1);
    assert_eq!(runtime.status().effects, 0);

    let intent = planned.decisions[0].intent.clone();
    runtime
        .observe(measured_episode(
            planned.identity,
            intent.clone(),
            1,
            -0.25,
            GateOutcome::Admitted,
            true,
        ))
        .expect("negative gold is evidence");
    let after_harm = runtime.learning().rlcd_summary();
    let authority_after_harm = runtime.learning().action_authority();
    assert_eq!(after_harm.harmful_observations, 1);
    assert_eq!(after_harm.useful_observations, 0);
    assert!(after_harm.mean_utility < 0.0);
    assert!(authority_after_harm < 0.5);
    assert_eq!(runtime.status().effects, 1);

    runtime
        .observe(measured_episode(
            planned.identity,
            intent.clone(),
            2,
            0.25,
            GateOutcome::Admitted,
            true,
        ))
        .expect("positive gold is evidence");
    let after_help = runtime.learning().rlcd_summary();
    assert_eq!(after_help.useful_observations, 1);
    assert_eq!(after_help.harmful_observations, 1);
    assert_eq!(runtime.learning().action_authority(), authority_after_harm);

    let before_failure = runtime.learning().rlcd_summary();
    let failure = runtime.observe(measured_episode(
        planned.identity,
        intent.clone(),
        3,
        -0.40,
        GateOutcome::Failed,
        true,
    ));
    assert!(failure.is_err());
    assert_eq!(runtime.learning().rlcd_summary(), before_failure);
    assert_eq!(metrics.applied, 1);

    let duplicate = runtime.observe(measured_episode(
        planned.identity,
        intent,
        2,
        0.25,
        GateOutcome::Admitted,
        true,
    ));
    assert!(duplicate.is_err());
    assert_eq!(runtime.learning().rlcd_summary(), after_help);

    let checkpoint = runtime.checkpoint();
    let restored =
        CognitiveRuntime::restore(CognitiveRollout::Active, generation, Some(checkpoint)).unwrap();
    assert_eq!(
        restored.learning().rlcd_summary(),
        runtime.learning().rlcd_summary()
    );
    assert_eq!(
        restored.learning().action_authority(),
        runtime.learning().action_authority()
    );

    let withheld = runtime.decide(apollo_engine::engine::cognitive_runtime::CognitiveRequest {
        state: Some(state.clone()),
        nominations: vec![boost(&state, 52, 0.55)],
        ..apollo_engine::engine::cognitive_runtime::CognitiveRequest::default()
    });
    let withheld = withheld.plan.expect("below-floor boost still plans");
    assert!(withheld.decisions.is_empty());
    assert_eq!(
        withheld.recommendations[0].withhold,
        Some(WithholdReason::BelowApplyFloor)
    );
    assert!(CognitiveCore::materialize_unified(&withheld).is_empty());
    assert_eq!(withheld.floor_gap.binding_total(), 1);
}

#[test]
fn funnel_snapshot_reconciles_action_abstention_block_and_execution_failure() {
    use apollo_engine::engine::cognitive_model::StageFunnelCounts;

    let state = state();
    let generation = CognitiveGeneration::new(GenerationId(0), None, 1);
    let mut runtime =
        CognitiveRuntime::from_generation(CognitiveRollout::Active, generation).unwrap();
    let output = runtime.decide(apollo_engine::engine::cognitive_runtime::CognitiveRequest {
        state: Some(state.clone()),
        nominations: vec![boost(&state, 71, 0.90), boost(&state, 72, 0.55)],
        ..apollo_engine::engine::cognitive_runtime::CognitiveRequest::default()
    });
    let plan = output.plan.expect("mixed evidence plans");
    assert!(plan.terminals_account_for(2));
    assert_eq!(plan.decisions.len(), 1);
    assert_eq!(plan.recommendations.len(), 1);
    assert!(output.may_materialize);
    let report = CognitiveCore::materialize_unified_report(&plan);
    let bridge = report.bridge_resolution();
    assert!(report.reconciles(plan.decisions.len()));
    assert!(bridge.conserves(plan.decisions.len()));
    let admitted = apollo_engine::engine::cognitive_model::account_unified_admission(
        &report.actions,
        &report.actions,
        &[],
    );
    assert!(admitted.conserves());
    assert_eq!(admitted.admitted, 1);

    let mut events = CycleDecisionEvents::default();
    events.push(ActuatorDecisionEvent::local(
        "boost:71",
        "Editor71",
        1,
        ActuatorDecisionOutcome::Applied,
        "unified-core",
        "applied",
    ));
    let mut metrics = ActuationMetrics::default();
    metrics.record_cycle(1, &events);
    assert_eq!(metrics.applied, 1);
    assert_eq!(runtime.status().effects, 0);
    runtime
        .observe(measured_episode(
            plan.identity,
            plan.decisions[0].intent.clone(),
            1,
            0.25,
            GateOutcome::Admitted,
            true,
        ))
        .expect("positive gold follows a measured effect");
    assert_eq!(runtime.learning().rlcd_summary().useful_observations, 1);
    assert!(runtime.learning().action_authority() <= 0.5);

    let acted = StageFunnelCounts {
        nominated: 2,
        recommendation: plan.recommendations.len() as u64,
        apply: plan.decisions.len() as u64,
        materialized: report.materialized_count() as u64,
        materialization_terminal_failure: bridge.failed as u64,
        admitted: admitted.admitted as u64,
        admission_blocked: admitted.blocked as u64,
        pending_admission: admitted.unattributed as u64,
        execution_started: metrics.applied,
        execution_success: metrics.applied,
        measured: 1,
        positive: runtime.learning().rlcd_summary().useful_observations,
        ..StageFunnelCounts::default()
    };
    assert!(acted.reconciles(), "{acted:?}");

    let blocked = apollo_engine::engine::cognitive_model::account_unified_admission(
        &report.actions,
        &[],
        &[(report.actions[0].clone(), "safety:protected-process")],
    );
    assert!(blocked.conserves());
    assert_eq!(blocked.admitted, 0);
    assert_eq!(blocked.blocked, 1);
    let blocked_funnel = StageFunnelCounts {
        nominated: 2,
        recommendation: 1,
        apply: 1,
        materialized: 1,
        admission_blocked: blocked.blocked as u64,
        ..StageFunnelCounts::default()
    };
    assert!(blocked_funnel.reconciles(), "{blocked_funnel:?}");
    assert_eq!(runtime.status().effects, 1);

    let mut failed_events = CycleDecisionEvents::default();
    failed_events.push(ActuatorDecisionEvent::local(
        "boost:71",
        "Editor71",
        1,
        ActuatorDecisionOutcome::Failed,
        "execute",
        "jetsam apply failed: host rejected the band",
    ));
    let mut failed_metrics = ActuationMetrics::default();
    failed_metrics.record_cycle(2, &failed_events);
    assert_eq!(failed_metrics.failed_execution, 1);
    assert_eq!(failed_metrics.applied, 0);
    let before_failure = runtime.learning().rlcd_summary();
    assert!(runtime
        .observe(measured_episode(
            plan.identity,
            plan.decisions[0].intent.clone(),
            3,
            -0.40,
            GateOutcome::Failed,
            true,
        ))
        .is_err());
    assert_eq!(runtime.learning().rlcd_summary(), before_failure);
    let failed_funnel = StageFunnelCounts {
        nominated: 1,
        apply: 1,
        materialized: 1,
        admitted: 1,
        execution_started: failed_metrics.failed_execution,
        execution_failure: failed_metrics.failed_execution,
        ..StageFunnelCounts::default()
    };
    assert!(failed_funnel.reconciles(), "{failed_funnel:?}");

    let mut shadow = CognitiveRuntime::new(CognitiveRollout::Shadow);
    let shadow_output = shadow.decide(apollo_engine::engine::cognitive_runtime::CognitiveRequest {
        state: Some(state.clone()),
        nominations: vec![boost(&state, 73, 0.90)],
        ..apollo_engine::engine::cognitive_runtime::CognitiveRequest::default()
    });
    assert!(!shadow_output.may_materialize);
    let shadow_plan = shadow_output.plan.expect("shadow still selects");
    assert_eq!(shadow_plan.decisions.len(), 1);
    let shadow_funnel = StageFunnelCounts {
        nominated: 1,
        apply: shadow_plan.decisions.len() as u64,
        withheld_before_materialization: shadow_plan.decisions.len() as u64,
        ..StageFunnelCounts::default()
    };
    assert!(shadow_funnel.reconciles(), "{shadow_funnel:?}");

    let mut broken = acted;
    broken.materialized = 0;
    assert!(!broken.reconciles());
}

fn state_at_pressure(pressure: f32) -> UnifiedState {
    let host = state();
    let snapshot = WorldStateSnapshot::new(
        host.identity.world,
        8,
        FeatureStore::try_new(1, vec![0.2]).unwrap(),
    )
    .unwrap();
    let capabilities = CapabilityGraph::try_new(4, "test", vec![]).unwrap();
    UnifiedState::encode(
        &snapshot,
        &capabilities,
        UnifiedStateInputs {
            generation: GenerationId(0),
            workload: RegionInput::fresh(vec![0.1]),
            memory: RegionInput::fresh(vec![0.27]),
            scheduling: RegionInput::fresh(vec![0.1]),
            visual: RegionInput::fresh(vec![0.1]),
            io_network: RegionInput::fresh(vec![0.1]),
            media: RegionInput::fresh(vec![0.1]),
            energy_thermal: RegionInput::fresh(vec![0.1]),
            survival: RegionInput::fresh(vec![0.1]),
            temporal_causal: RegionInput::fresh(vec![0.1]),
            legacy: LegacyCoreSignals {
                pressure: Some(pressure),
                ..LegacyCoreSignals::default()
            },
            ..UnifiedStateInputs::default()
        },
    )
    .unwrap_or(host)
}

fn family_episode(
    identity: apollo_engine::engine::cognitive_contract::CognitiveIdentity,
    id: u64,
    proposed: UnifiedIntent,
    utility: f32,
    predicted: f32,
    objective: ActuatorObjective,
) -> LearningEpisode {
    LearningEpisode {
        identity,
        decision_id: DecisionId(id),
        proposed,
        gate: GateOutcome::Admitted,
        terminal_reason: String::new(),
        evidence: BoundedSupportSet::new(),
        tier: EvidenceTier::Gold,
        attribution: AttributionQuality::Local,
        effect: Some(MeasuredEffect {
            utility_delta: utility,
            confidence: 1.0,
        }),
        predicted_effectiveness: Some(predicted),
        rlcd_feedback: Some(RlcdOutcomeFeedback {
            objective,
            horizon_cycles: 2,
            pressure_before: 0.20,
            effective: utility > 0.0,
            utility,
            quality: 0.90,
        }),
        materialization_id: None,
        admission_id: None,
        execution_id: None,
        execution_result: String::new(),
    }
}

fn train(runtime: &mut CognitiveRuntime, host: &UnifiedState, episodes: Vec<LearningEpisode>) {
    runtime.decide(CognitiveRequest {
        state: Some(host.clone()),
        ..CognitiveRequest::default()
    });
    for episode in episodes {
        runtime.observe(episode).expect("measured episode");
    }
}

#[test]
fn measured_effectiveness_reaches_the_bridge_without_moving_floors() {
    let host = state_at_pressure(0.20);
    let generation = CognitiveGeneration::new(GenerationId(0), None, 1);
    let mut runtime =
        CognitiveRuntime::from_generation(CognitiveRollout::Active, generation).unwrap();
    let mut episodes = Vec::new();
    for id in 1..=8 {
        episodes.push(family_episode(
            host.identity,
            id,
            UnifiedIntent::ProcessBoost(ProcessIntent {
                target: CognitiveProcessTarget::try_new(7, "Editor".into(), 10, 0).unwrap(),
                rationale: IntentRationale {
                    reason: "interactive".into(),
                    decision_reason: DecisionReason::InteractiveFocus,
                },
            }),
            0.40,
            0.0,
            ActuatorObjective::Responsiveness,
        ));
    }
    train(&mut runtime, &host, episodes);
    assert_eq!(runtime.learning().action_authority(), 0.5);

    let mut strong = boost(&host, 7, 0.80);
    strong.uncertainty = BoundedProbability::try_new(0.30).unwrap();
    strong.expected.objective = ActuatorObjective::Responsiveness;
    strong.expected.horizon_cycles = 2;
    let mut weak = boost(&host, 8, 0.59);
    weak.expected.objective = ActuatorObjective::Responsiveness;
    weak.expected.horizon_cycles = 2;
    let output = runtime.decide(CognitiveRequest {
        state: Some(host.clone()),
        nominations: vec![strong, weak],
        ..CognitiveRequest::default()
    });
    let plan = output.plan.expect("plan");
    assert_eq!(plan.decisions.len(), 1);
    assert!(plan.decisions[0].withhold.is_none());
    assert!(plan
        .recommendations
        .iter()
        .any(|decision| decision.withhold == Some(WithholdReason::BelowApplyFloor)));
    let bridge = CognitiveCore::materialize_unified_report(&plan);
    assert_eq!(bridge.bridge_resolution().attempted, 1);
    assert_eq!(bridge.materialized_count(), 1);
    assert!(output.may_materialize);
}

#[test]
fn negative_evidence_does_not_authorize_another_family() {
    let host = state_at_pressure(0.20);
    let generation = CognitiveGeneration::new(GenerationId(0), None, 1);
    let mut runtime =
        CognitiveRuntime::from_generation(CognitiveRollout::Active, generation).unwrap();
    let boost_intent = UnifiedIntent::ProcessBoost(ProcessIntent {
        target: CognitiveProcessTarget::try_new(7, "Editor".into(), 10, 0).unwrap(),
        rationale: IntentRationale {
            reason: "interactive".into(),
            decision_reason: DecisionReason::InteractiveFocus,
        },
    });
    let mut harm = Vec::new();
    for id in 1..=8 {
        harm.push(family_episode(
            host.identity,
            id,
            boost_intent.clone(),
            -1.0,
            0.90,
            ActuatorObjective::Responsiveness,
        ));
    }
    train(&mut runtime, &host, harm);
    let harmed = runtime.learning().action_authority();
    assert!(harmed < 0.5);

    let throttle = ActionNomination::try_new_scored(
        host.identity,
        NominationSource::NativeTargeting,
        origin(80),
        UnifiedIntent::ProcessThrottle(ThrottleIntent {
            process: ProcessIntent {
                target: CognitiveProcessTarget::try_new(9, "Batch".into(), 10, 0).unwrap(),
                rationale: IntentRationale {
                    reason: "pressure".into(),
                    decision_reason: DecisionReason::PressureContext,
                },
            },
            aggressive: false,
        }),
        ExpectedOutcome {
            objective: ActuatorObjective::PressureRelief,
            direction: OutcomeDirection::Improve,
            horizon_cycles: 2,
        },
        BoundedProbability::try_new(0.80).unwrap(),
        BoundedProbability::try_new(0.80).unwrap(),
        BoundedProbability::try_new(0.30).unwrap(),
        EvidenceTier::Gold,
    )
    .unwrap();
    let blocked = runtime.decide(CognitiveRequest {
        state: Some(host.clone()),
        nominations: vec![throttle],
        ..CognitiveRequest::default()
    });
    let blocked_plan = blocked.plan.expect("plan");
    assert!(blocked_plan.decisions.is_empty());
    assert_eq!(
        blocked_plan.recommendations[0].floor_binding,
        Some(FloorBinding::AuthorityCap)
    );
    assert_eq!(
        CognitiveCore::materialize_unified_report(&blocked_plan)
            .bridge_resolution()
            .attempted,
        0
    );

    let throttle_intent = UnifiedIntent::ProcessThrottle(ThrottleIntent {
        process: ProcessIntent {
            target: CognitiveProcessTarget::try_new(9, "Batch".into(), 10, 0).unwrap(),
            rationale: IntentRationale {
                reason: "pressure".into(),
                decision_reason: DecisionReason::PressureContext,
            },
        },
        aggressive: false,
    });
    let mut help = Vec::new();
    for id in 21..=28 {
        help.push(family_episode(
            host.identity,
            id,
            throttle_intent.clone(),
            0.40,
            0.0,
            ActuatorObjective::PressureRelief,
        ));
    }
    for episode in help {
        runtime.observe(episode).expect("throttle evidence");
    }
    assert_eq!(runtime.learning().action_authority(), harmed);

    let eligible = ActionNomination::try_new_scored(
        host.identity,
        NominationSource::NativeTargeting,
        origin(81),
        throttle_intent,
        ExpectedOutcome {
            objective: ActuatorObjective::PressureRelief,
            direction: OutcomeDirection::Improve,
            horizon_cycles: 2,
        },
        BoundedProbability::try_new(0.80).unwrap(),
        BoundedProbability::try_new(0.80).unwrap(),
        BoundedProbability::try_new(0.30).unwrap(),
        EvidenceTier::Gold,
    )
    .unwrap();
    let opened = runtime.decide(CognitiveRequest {
        state: Some(host),
        nominations: vec![eligible],
        ..CognitiveRequest::default()
    });
    let opened_plan = opened.plan.expect("plan");
    assert_eq!(opened_plan.decisions.len(), 1);
    assert_eq!(
        CognitiveCore::materialize_unified_report(&opened_plan)
            .bridge_resolution()
            .attempted,
        1
    );
}

fn identity_shifted(
    identity: CognitiveIdentity,
    revision: u64,
    capability_revision: u64,
) -> CognitiveIdentity {
    let mut world = identity.world;
    world.revision = revision;
    world.capability_revision = capability_revision;
    CognitiveIdentity::try_new(world, identity.generation).unwrap()
}

#[test]
fn stale_revision_and_foreign_scope_do_not_reuse_rlcd_evidence() {
    let host = state_at_pressure(0.20);
    let generation = CognitiveGeneration::new(GenerationId(0), None, 1);
    let mut runtime =
        CognitiveRuntime::from_generation(CognitiveRollout::Active, generation).unwrap();
    let boost_intent = UnifiedIntent::ProcessBoost(ProcessIntent {
        target: CognitiveProcessTarget::try_new(7, "Editor".into(), 10, 0).unwrap(),
        rationale: IntentRationale {
            reason: "interactive".into(),
            decision_reason: DecisionReason::InteractiveFocus,
        },
    });
    let mut harm = Vec::new();
    for id in 1..=8 {
        harm.push(family_episode(
            host.identity,
            id,
            boost_intent.clone(),
            -1.0,
            0.90,
            ActuatorObjective::Responsiveness,
        ));
    }
    train(&mut runtime, &host, harm);
    let harmed = runtime.learning().action_authority();
    assert!(harmed < 0.5);

    let throttle_intent = UnifiedIntent::ProcessThrottle(ThrottleIntent {
        process: ProcessIntent {
            target: CognitiveProcessTarget::try_new(9, "Batch".into(), 10, 0).unwrap(),
            rationale: IntentRationale {
                reason: "pressure".into(),
                decision_reason: DecisionReason::PressureContext,
            },
        },
        aggressive: false,
    });
    for id in 21..=28 {
        runtime
            .observe(family_episode(
                host.identity,
                id,
                throttle_intent.clone(),
                0.40,
                0.0,
                ActuatorObjective::PressureRelief,
            ))
            .expect("throttle evidence");
    }

    let nomination_at = |identity: CognitiveIdentity| {
        ActionNomination::try_new_scored(
            identity,
            NominationSource::NativeTargeting,
            origin(81),
            throttle_intent.clone(),
            ExpectedOutcome {
                objective: ActuatorObjective::PressureRelief,
                direction: OutcomeDirection::Improve,
                horizon_cycles: 2,
            },
            BoundedProbability::try_new(0.80).unwrap(),
            BoundedProbability::try_new(0.80).unwrap(),
            BoundedProbability::try_new(0.30).unwrap(),
            EvidenceTier::Gold,
        )
        .unwrap()
    };
    let current = nomination_at(host.identity);
    let stale = nomination_at(identity_shifted(
        host.identity,
        host.identity.world.revision + 65,
        host.identity.world.capability_revision,
    ));
    let foreign = nomination_at(identity_shifted(
        host.identity,
        host.identity.world.revision,
        host.identity.world.capability_revision + 1,
    ));
    let learning = runtime.learning();
    assert_eq!(
        learning.authority_for_nomination(&current, Some(0.20)),
        harmed.max(0.5)
    );
    assert_eq!(
        learning.authority_for_nomination(&stale, Some(0.20)),
        harmed
    );
    assert_eq!(
        learning.authority_for_nomination(&foreign, Some(0.20)),
        harmed
    );

    let boost_at = |identity: CognitiveIdentity| {
        ActionNomination::try_new_scored(
            identity,
            NominationSource::NativeTargeting,
            origin(82),
            boost_intent.clone(),
            ExpectedOutcome {
                objective: ActuatorObjective::Responsiveness,
                direction: OutcomeDirection::Improve,
                horizon_cycles: 2,
            },
            BoundedProbability::try_new(0.80).unwrap(),
            BoundedProbability::try_new(0.80).unwrap(),
            BoundedProbability::try_new(0.30).unwrap(),
            EvidenceTier::Gold,
        )
        .unwrap()
    };
    let mut same_scope = boost_at(host.identity);
    learning.calibrate_nomination(&mut same_scope, Some(0.20));
    assert!(same_scope.probability.get() < 0.80);
    let mut old_revision = boost_at(identity_shifted(
        host.identity,
        host.identity.world.revision + 65,
        host.identity.world.capability_revision,
    ));
    learning.calibrate_nomination(&mut old_revision, Some(0.20));
    assert_eq!(old_revision.probability.get(), 0.80);
    let mut other_scope = boost_at(identity_shifted(
        host.identity,
        host.identity.world.revision,
        host.identity.world.capability_revision + 1,
    ));
    learning.calibrate_nomination(&mut other_scope, Some(0.20));
    assert_eq!(other_scope.probability.get(), 0.80);
}

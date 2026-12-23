use apollo_engine::engine::machine_understanding::*;
use apollo_engine::engine::world_state::WorldIdentity;

fn identity(revision: u64) -> UnderstandingIdentity {
    UnderstandingIdentity::new(WorldIdentity {
        daemon_epoch: 42,
        revision,
        workload_id: 1,
        capability_revision: 7,
        thermal_revision: 1,
        process_revision: 1,
        session_revision: 1,
        kill_switch: false,
        sleeping: false,
    })
}

fn origin() -> UnderstandingOrigin {
    UnderstandingOrigin {
        installation_id: 123,
        schema_version: 1,
    }
}

fn machine() -> (MachineUnderstandingRuntime, ProducerPermit) {
    let mut runtime = MachineUnderstandingRuntime::new(identity(1), origin());
    let permit = runtime
        .authorize_source(
            SourceId(1),
            1,
            1,
            &[
                DESC_PRESSURE,
                DESC_PROCESS_CPU,
                DESC_PROCESS_MEMORY,
                DESC_PARENT,
            ],
            true,
        )
        .unwrap();
    (runtime, permit)
}

fn pressure(sequence: u64, value: f64, revision: u64) -> MachineFact {
    MachineFact {
        id: FactId(sequence),
        identity: identity(revision),
        entity: EntityId(1),
        entity_kind: EntityKind::Host,
        descriptor: DESC_PRESSURE,
        source: SourceId(1),
        source_generation: 1,
        sequence,
        observed_host_ns: sequence * 1_000_000,
        expires_host_ns: sequence * 1_000_000 + 5_000_000_000,
        value: Some(FactValue::Scalar { value }),
        quality: ObservationQuality::Direct,
        confidence: 1.0,
        evidence: None,
    }
}

fn advance(runtime: &mut MachineUnderstandingRuntime, revision: u64, clock: u64) {
    runtime.advance(UnderstandingCycleInput {
        identity: identity(revision),
        now_host_ns: clock,
        workload: WorkloadClass::Other,
        cycle_p95_ms: Some(43.0),
        optional_work_allowed: true,
    });
}

#[test]
fn missing_is_not_a_measured_zero_and_units_cannot_be_confused() {
    let (mut runtime, permit) = machine();
    advance(&mut runtime, 2, 1_000_000);
    let mut fact = pressure(1, 25.0, 2);
    assert_eq!(
        runtime.ingest(&permit, fact.clone(), 1_000_000),
        IngestDisposition::Invalid
    );
    fact.value = None;
    fact.quality = ObservationQuality::Unavailable;
    assert_eq!(
        runtime.ingest(&permit, fact.clone(), 1_000_000),
        IngestDisposition::Inserted
    );
    let snapshot = runtime.advance(UnderstandingCycleInput {
        identity: identity(3),
        now_host_ns: 2_000_000,
        workload: WorkloadClass::Other,
        cycle_p95_ms: None,
        optional_work_allowed: false,
    });
    assert!(snapshot.projection.slots[7].is_none());
    assert_eq!(snapshot.projection.slots[1].unwrap().value, 0.0);
    assert!(runtime.answer(UnderstandingQuery::Inventory).claims[0]
        .value
        .is_none());
}

#[test]
fn duplicate_replay_future_and_nan_do_not_consume_sequence() {
    let (mut runtime, permit) = machine();
    advance(&mut runtime, 2, 10_000_000);
    let mut fact = pressure(1, f64::NAN, 2);
    assert_eq!(
        runtime.ingest(&permit, fact.clone(), 10_000_000),
        IngestDisposition::Invalid
    );
    fact.value = Some(FactValue::Scalar { value: 0.32 });
    assert_eq!(
        runtime.ingest(&permit, fact.clone(), 10_000_000),
        IngestDisposition::Inserted
    );
    assert_eq!(
        runtime.ingest(&permit, fact.clone(), 10_000_000),
        IngestDisposition::Duplicate
    );
    fact.sequence = 0;
    assert_eq!(
        runtime.ingest(&permit, fact.clone(), 10_000_000),
        IngestDisposition::OutOfOrder
    );
    fact.sequence = 2;
    fact.observed_host_ns = 11_000_000;
    assert_eq!(
        runtime.ingest(&permit, fact, 10_000_000),
        IngestDisposition::Invalid
    );
    assert_eq!(runtime.snapshot().self_model.facts_admitted, 0); // not published until advance
}

#[test]
fn forged_permit_and_revocation_reject_live_facts() {
    let (mut runtime, old_permit) = machine();
    advance(&mut runtime, 2, 20_000_000);
    let mut fact = pressure(1, 0.3, 2);
    assert_eq!(
        runtime.ingest(&old_permit, fact.clone(), 20_000_000),
        IngestDisposition::Inserted
    );
    let replacement = runtime
        .authorize_source(SourceId(1), 2, 1, &[DESC_PRESSURE], true)
        .unwrap();
    fact.source_generation = 2;
    fact.sequence = 2;
    assert_eq!(
        runtime.ingest(&old_permit, fact.clone(), 20_000_000),
        IngestDisposition::PermissionRejected
    );
    assert_eq!(
        runtime.ingest(&replacement, fact.clone(), 20_000_000),
        IngestDisposition::Inserted
    );
    runtime.revoke_source(SourceId(1));
    assert_eq!(
        runtime.ingest(&replacement, fact, 20_000_000),
        IngestDisposition::PermissionRejected
    );
    advance(&mut runtime, 3, 21_000_000);
    assert!(runtime
        .answer(UnderstandingQuery::Inventory)
        .claims
        .is_empty());
}

#[test]
fn independent_process_births_have_independent_historical_identity() {
    let old = process_instance_id(42, 900, 300).unwrap();
    let new = process_instance_id(42, 900, 301).unwrap();
    assert_ne!(old, new);
    assert_ne!(old, process_instance_id(43, 900, 300).unwrap());
    assert!(process_instance_id(42, 900, 0).is_none());
}

#[test]
fn scenario_query_declines_unsupported_app_display_and_network_effects() {
    let (mut runtime, _permit) = machine();
    let now_ns = 10_000_000;
    advance(&mut runtime, 2, now_ns);
    let snapshot = runtime.snapshot();
    for scenario in [
        UnderstandingScenario::OpenApplication,
        UnderstandingScenario::AttachDisplay,
        UnderstandingScenario::ChangeNetwork,
    ] {
        let query = UnderstandingQuery::Scenario {
            scenario,
            descriptor: DESC_APOLLO_CYCLE,
        };
        let json = serde_json::to_string(&query).expect("protocol serialization");
        let parsed: UnderstandingQuery = serde_json::from_str(&json).unwrap();
        let reply = snapshot.answer_at(parsed, now_ns);
        let estimate = reply.scenario.expect("explicit absence, never fake zero");
        assert_eq!(
            estimate.support,
            ScenarioSupport::UnsupportedSensorOrTransition
        );
        assert_eq!(estimate.contextual_estimate, None);
        assert_eq!(estimate.issued_ns, None);
        assert_eq!(estimate.quality, ObservationQuality::Unavailable);
        assert!(!estimate.causal_verified);
        let stale = snapshot.answer_at(query, now_ns + 6_000_000_000);
        assert_eq!(stale.scenario.unwrap().support, ScenarioSupport::Stale);
    }
    let unsupported_compilation = snapshot
        .answer_at(
            UnderstandingQuery::Scenario {
                scenario: UnderstandingScenario::StartCompilation,
                descriptor: DESC_PRESSURE,
            },
            now_ns,
        )
        .scenario
        .unwrap();
    assert_eq!(
        unsupported_compilation.support,
        ScenarioSupport::InsufficientIndependentEpisodes
    );
    assert_eq!(unsupported_compilation.independent_training_episodes, 0);
}

#[test]
fn lineage_query_without_live_candidate_reports_missing_not_implicit_promotion() {
    let (mut runtime, _permit) = machine();
    advance(&mut runtime, 2, 10_000_000);
    let reply = runtime.snapshot().answer_at(
        UnderstandingQuery::ExplainExpansion { candidate_id: 999 },
        10_000_000,
    );
    assert_eq!(reply.expansion_lineage, None);
    assert!(reply.answer.missing.contains(&CoverageGap::SemanticUnknown));
    assert_eq!(runtime.snapshot().projection.promoted_interval_width, None);
    assert_eq!(runtime.snapshot().self_model.verified_benefit, None);
}

#[test]
fn stale_publisher_never_returns_fresh_inventory_census_or_self_resource_claims() {
    let (mut runtime, permit) = machine();
    advance(&mut runtime, 2, 10_000_000);
    let mut observed = pressure(1, 0.4, 2);
    observed.observed_host_ns = 10_000_000;
    observed.expires_host_ns = 5_010_000_000;
    assert_eq!(
        runtime.ingest(&permit, observed, 10_000_000),
        IngestDisposition::Inserted
    );
    advance(&mut runtime, 3, 20_000_000);
    let snapshot = runtime.snapshot();
    assert!(snapshot.entities.iter().any(|entity| entity.fresh));
    let reply = snapshot.answer_at(UnderstandingQuery::Inventory, 6_020_000_000);
    assert!(reply.answer.missing.contains(&CoverageGap::Stale));
    assert!(reply.entities.is_empty());
    assert_eq!(reply.total_entities, 0);
    assert!(reply.source_census.is_empty());
    assert!(reply.answer.claims.is_empty());
    assert!(!reply.self_model.optional_work_allowed);
    assert_eq!(reply.self_model.own_rss_bytes, None);
    assert_eq!(reply.self_model.cycle_p95_ms, None);
}

#[test]
fn normal_workload_creates_episodes_and_context_change_preserves_history() {
    let (mut runtime, _) = machine();
    advance(&mut runtime, 2, 3_000_000);
    runtime.advance(UnderstandingCycleInput {
        identity: identity(3),
        now_host_ns: 4_000_000,
        workload: WorkloadClass::Compiling,
        cycle_p95_ms: Some(45.0),
        optional_work_allowed: true,
    });
    let mut changed = identity(4);
    changed.context_revision = 2;
    let snapshot = runtime.advance(UnderstandingCycleInput {
        identity: changed,
        now_host_ns: 5_000_000,
        workload: WorkloadClass::Idle,
        cycle_p95_ms: None,
        optional_work_allowed: false,
    });
    assert_eq!(snapshot.episodes.len(), 3);
    assert_eq!(snapshot.identity.world.capability_revision, 7);
    assert!(snapshot.projection.slots[7].is_none());
}

#[test]
fn prospective_forecast_is_not_causal_gold_or_a_permission() {
    let (mut runtime, permit) = machine();
    advance(&mut runtime, 2, 1_000_000);
    for sample in 1..65_u64 {
        let revision = sample + 2;
        let observed_ns = sample * 1_000_000_000;
        advance(&mut runtime, revision, observed_ns);
        let mut fact = pressure(sample, 0.45 + (sample % 7) as f64 / 100.0, revision);
        fact.observed_host_ns = observed_ns;
        fact.expires_host_ns = observed_ns + 5_000_000_000;
        assert!(matches!(
            runtime.ingest(&permit, fact, observed_ns),
            IngestDisposition::Inserted | IngestDisposition::Updated
        ));
    }
    let snapshot = runtime.advance(UnderstandingCycleInput {
        identity: identity(68),
        now_host_ns: 65_000_000_000,
        workload: WorkloadClass::Other,
        cycle_p95_ms: Some(50.0),
        optional_work_allowed: true,
    });
    assert!(!snapshot.forecasts.is_empty());
    assert!(snapshot.self_model.forecast_resolved > 0);
    assert_eq!(snapshot.self_model.verified_benefit, None);
    assert!(snapshot
        .expansions
        .iter()
        .all(|candidate| { candidate.stage != ExpansionStage::Active }));
    assert!(!runtime
        .answer(UnderstandingQuery::Predict {
            descriptor: DESC_PRESSURE
        })
        .claims
        .is_empty());
}

#[test]
fn lack_of_optional_budget_suspends_learning_but_preserves_observation() {
    let (mut runtime, permit) = machine();
    runtime.advance(UnderstandingCycleInput {
        identity: identity(2),
        now_host_ns: 5_000_000,
        workload: WorkloadClass::Idle,
        cycle_p95_ms: Some(22.0),
        optional_work_allowed: false,
    });
    assert_eq!(
        runtime.ingest(&permit, pressure(1, 0.21, 2), 5_000_000),
        IngestDisposition::Inserted
    );
    let snapshot = runtime.advance(UnderstandingCycleInput {
        identity: identity(3),
        now_host_ns: 6_000_000,
        workload: WorkloadClass::Idle,
        cycle_p95_ms: Some(22.0),
        optional_work_allowed: false,
    });
    assert!(snapshot.forecasts.is_empty());
    assert!(!snapshot.self_model.optional_work_allowed);
    assert_eq!(
        runtime.answer(UnderstandingQuery::Inventory).claims.len(),
        1
    );
}

#[test]
fn checkpoint_rejects_wrong_origin_and_does_not_resurrect_live_processes() {
    let (mut runtime, permit) = machine();
    advance(&mut runtime, 2, 3_000_000);
    runtime.ingest(&permit, pressure(1, 0.2, 2), 3_000_000);
    let path = std::env::temp_dir().join(format!("apollo-understanding-{}", std::process::id()));
    let store = UnderstandingStore::new(&path);
    store.save(&runtime).unwrap();
    assert!(store
        .load(UnderstandingOrigin {
            installation_id: 444,
            schema_version: 1
        })
        .unwrap()
        .is_none());
    let checkpoint = store.load(origin()).unwrap().unwrap();
    let mut restored = MachineUnderstandingRuntime::new(identity(1), origin());
    checkpoint.restore_into(&mut restored).unwrap();
    assert!(restored
        .answer(UnderstandingQuery::Inventory)
        .claims
        .is_empty());
    let _ = std::fs::remove_dir_all(&path);
}

#[test]
fn declarative_expansion_is_bounded_typed_and_missing_is_never_zero() {
    let expression = ExpansionManifest::ema(SourceId(1), DESC_PRESSURE);
    let registrar = |descriptor| (descriptor == DESC_PRESSURE).then_some(Unit::Fraction);
    assert_eq!(expression.validate(registrar), Ok(Unit::Fraction));
    assert_eq!(expression.evaluate(&[None], Some(0.3), registrar), Ok(None));
    let observed = expression
        .evaluate(
            &[Some(NumericSample {
                value: 0.7,
                unit: Unit::Fraction,
            })],
            Some(0.3),
            registrar,
        )
        .unwrap()
        .unwrap();
    assert!((observed.value - 0.44).abs() < 0.001);
    assert_eq!(observed.unit, Unit::Fraction);
    let wrong = [Some(NumericSample {
        value: 0.7,
        unit: Unit::Bytes,
    })];
    assert_eq!(
        expression.evaluate(&wrong, Some(0.3), registrar),
        Err(ExpansionError::UnitMismatch)
    );
    let invalid = ExpansionManifest {
        schema_version: 1,
        source: SourceId(1),
        inputs: vec![DESC_PRESSURE],
        operations: vec![
            Transform::Input { index: 1 },
            Transform::Ema {
                node: 1,
                alpha: 0.5,
            },
        ],
        output: 1,
        budget_us: 20,
    };
    assert_eq!(
        invalid.validate(registrar),
        Err(ExpansionError::InvalidGraph)
    );
}

#[test]
fn source_revocation_keeps_other_producer_forecasts_and_marks_uncertainty() {
    let (mut runtime, process_permit) = machine();
    let host_permit = runtime
        .authorize_source(SourceId(2), 1, 1, &[DESC_APOLLO_CYCLE], true)
        .unwrap();
    advance(&mut runtime, 2, 100_000_000);
    assert_eq!(
        runtime.ingest(&process_permit, pressure(1, 0.23, 2), 100_000_000),
        IngestDisposition::Inserted
    );
    let mut host = pressure(1, 37.0, 2);
    host.source = SourceId(2);
    host.descriptor = DESC_APOLLO_CYCLE;
    host.entity = EntityId(9);
    // The host producer is sampled within the current Other episode (100ms),
    // not an old 1ms sample arriving after this episode began. R28e rightly
    // excludes that old-class evidence from starting a new predictor.
    host.observed_host_ns = 100_000_000;
    host.expires_host_ns = 5_100_000_000;
    assert_eq!(
        runtime.ingest(&host_permit, host.clone(), 100_000_000),
        IngestDisposition::Inserted
    );
    host.id = FactId(2);
    host.sequence = 2;
    host.observed_host_ns = 101_000_000;
    host.expires_host_ns = 5_101_000_000;
    assert_eq!(
        runtime.ingest(&host_permit, host, 101_000_000),
        IngestDisposition::Updated
    );
    runtime.revoke_source(SourceId(1));
    let snapshot = runtime.advance(UnderstandingCycleInput {
        identity: identity(3),
        now_host_ns: 101_000_000,
        workload: WorkloadClass::Other,
        cycle_p95_ms: None,
        optional_work_allowed: true,
    });
    assert!(snapshot
        .forecasts
        .iter()
        .any(|forecast| { forecast.source == SourceId(2) }));
    assert!(!snapshot
        .forecasts
        .iter()
        .any(|forecast| { forecast.source == SourceId(1) }));
    let reply = snapshot.answer(UnderstandingQuery::KnowledgeGaps);
    assert!(reply
        .answer
        .missing
        .contains(&CoverageGap::PermissionDenied));
}

#[test]
fn explanations_are_revision_bounded_changes_not_a_fake_historical_replay() {
    let (mut runtime, permit) = machine();
    advance(&mut runtime, 2, 10_000_000);
    let first = pressure(1, 0.25, 2);
    assert_eq!(
        runtime.ingest(&permit, first, 10_000_000),
        IngestDisposition::Inserted
    );
    advance(&mut runtime, 3, 11_000_000);
    let second = pressure(2, 0.42, 3);
    assert_eq!(
        runtime.ingest(&permit, second, 11_000_000),
        IngestDisposition::Updated
    );
    let snapshot = runtime.advance(UnderstandingCycleInput {
        identity: identity(4),
        now_host_ns: 12_000_000,
        workload: WorkloadClass::Other,
        cycle_p95_ms: None,
        optional_work_allowed: false,
    });
    let reply = snapshot.answer(UnderstandingQuery::ExplainChange {
        from_revision: 2,
        to_revision: 3,
    });
    assert_eq!(reply.changes.len(), 1);
    assert_eq!(reply.changes[0].kind, ChangeKind::Updated);
    assert_eq!(
        reply.changes[0].previous,
        Some(FactValue::Scalar { value: 0.25 })
    );
    assert_eq!(
        reply.changes[0].current,
        Some(FactValue::Scalar { value: 0.42 })
    );
    assert!(reply.answer.claims.is_empty());
}

#[test]
fn forecast_promotion_requires_independent_episodes_and_elapsed_time() {
    let (mut runtime, permit) = machine();
    advance(&mut runtime, 2, 10_000_000);
    for sample in 1..750_u64 {
        let revision = sample + 2;
        let now = sample * 1_000_000_000 + 100_000_000;
        advance(&mut runtime, revision, now);
        let mut fact = pressure(sample, 0.30 + (sample % 8) as f64 / 100.0, revision);
        fact.observed_host_ns = now;
        fact.expires_host_ns = now + 5_000_000_000;
        assert!(matches!(
            runtime.ingest(&permit, fact, now),
            IngestDisposition::Inserted | IngestDisposition::Updated
        ));
    }
    let snapshot = runtime.advance(UnderstandingCycleInput {
        identity: identity(752),
        now_host_ns: 751_100_000_000,
        workload: WorkloadClass::Idle,
        cycle_p95_ms: None,
        optional_work_allowed: true,
    });
    assert!(snapshot
        .forecast_scores
        .iter()
        .any(|score| score.resolved >= 32));
    assert!(snapshot.expansions.iter().all(|candidate| {
        candidate.stage != ExpansionStage::Active && candidate.stage != ExpansionStage::Canary
    }));
    assert_eq!(snapshot.self_model.verified_benefit, None);
}

#[test]
fn protocol_rejects_unprivileged_machine_inventory_and_keeps_gates_unmodified() {
    use apollo_engine::engine::protocol::DaemonRequest;
    assert!(DaemonRequest::GetUnderstanding {
        query: UnderstandingQuery::Inventory
    }
    .is_privileged());
    let request = DaemonRequest::GetUnderstanding {
        query: UnderstandingQuery::KnowledgeGaps,
    };
    let encoded = serde_json::to_vec(&request).unwrap();
    let restored: DaemonRequest = serde_json::from_slice(&encoded).unwrap();
    assert!(restored.is_privileged());
}

#[test]
fn unobserved_and_expired_signals_never_manufacture_coverage_or_live_claims() {
    let (mut runtime, permit) = machine();
    advance(&mut runtime, 2, 10_000_000);
    let mut unknown = pressure(1, 0.0, 2);
    unknown.value = None;
    unknown.quality = ObservationQuality::Unavailable;
    assert_eq!(
        runtime.ingest(&permit, unknown, 10_000_000),
        IngestDisposition::Inserted
    );
    let snap = runtime.advance(UnderstandingCycleInput {
        identity: identity(3),
        now_host_ns: 11_000_000,
        workload: WorkloadClass::Unknown,
        cycle_p95_ms: None,
        optional_work_allowed: false,
    });
    assert_eq!(snap.projection.slots[0].unwrap().value, 0.0);
    assert!(!snap.entities.iter().any(|node| node.id == EntityId(1)));
    assert!(snap
        .answer(UnderstandingQuery::Inventory)
        .answer
        .claims
        .is_empty());
    assert!(snap
        .answer_at(UnderstandingQuery::Inventory, 6_011_000_000)
        .answer
        .missing
        .contains(&CoverageGap::Stale));

    let fact = pressure(2, 0.3, 3);
    assert_eq!(
        runtime.ingest(&permit, fact, 11_000_000),
        IngestDisposition::Updated
    );
    let snap = runtime.advance(UnderstandingCycleInput {
        identity: identity(4),
        now_host_ns: 12_000_000,
        workload: WorkloadClass::Idle,
        cycle_p95_ms: None,
        optional_work_allowed: false,
    });
    assert_eq!(
        snap.answer(UnderstandingQuery::Inventory)
            .answer
            .claims
            .len(),
        1
    );
    let stale = snap.answer_at(UnderstandingQuery::Inventory, 6_012_000_000);
    assert!(stale.answer.claims.is_empty());
    assert!(stale.answer.missing.contains(&CoverageGap::Stale));
}

#[test]
fn t10_t11_expired_series_cannot_borrow_sibling_direct_for_ready_expansion_query() {
    let (mut runtime, permit) = machine();
    let now = 60_000_000_000;
    advance(&mut runtime, 2, now);

    let mut a = pressure(1, 0.3, 2);
    a.observed_host_ns = now;
    a.expires_host_ns = now + 1_000_000_000;
    assert_eq!(runtime.ingest(&permit, a, now), IngestDisposition::Inserted);

    // Distinct Direct B keeps the SOURCE Verified but cannot lend authority
    // to old candidate A, whose exact descriptor/entity evidence expires.
    let mut b = pressure(2, 0.4, 2);
    b.entity = EntityId(2);
    b.descriptor = DESC_PROCESS_CPU;
    b.observed_host_ns = now;
    b.expires_host_ns = now + 5_000_000_000;
    assert_eq!(runtime.ingest(&permit, b, now), IngestDisposition::Inserted);
    let mut snapshot = (*runtime.publish_cycle(now)).clone();
    let candidate = ExpansionCandidate {
        id: 779,
        entity: Some(EntityId(1)),
        descriptor: DESC_PRESSURE,
        kind: ExpansionKind::Predictor,
        manifest: ExpansionManifest::ema(SourceId(1), DESC_PRESSURE),
        stage: ExpansionStage::Canary,
        parent_generation: 2,
        source_generation: 1,
        holdout_outcomes: 10,
        canary_outcomes: 10,
        mean_improvement: Some(0.2),
        confidence_lower: Some(0.1),
        last_updated_ns: now,
        ready_for_authority: true,
        evaluations: 10,
        execution_failures: 0,
        last_evaluation_us: 1,
        cost_overrun_streak: 0,
        admitted_rsi_generation: None,
        active_contexts: vec![WorkloadClass::Other],
    };
    snapshot.expansions.push(candidate);

    let fresh = snapshot.answer_at(
        UnderstandingQuery::ExplainExpansion { candidate_id: 779 },
        now,
    );
    assert!(
        fresh
            .expansion_lineage
            .as_ref()
            .unwrap()
            .ready_for_authority
    );
    assert!(fresh.expansions[0].ready_for_authority);

    let read_at = now + 2_000_000_000; // within 5s model freshness window
    let stale_a = snapshot.answer_at(
        UnderstandingQuery::ExplainExpansion { candidate_id: 779 },
        read_at,
    );
    assert_eq!(
        stale_a.coverage.get(&SourceId(1)),
        Some(&SourceStatus::Verified)
    );
    assert_eq!(
        stale_a.expansion_lineage.as_ref().unwrap().stage,
        ExpansionStage::Canary
    );
    assert!(
        !stale_a
            .expansion_lineage
            .as_ref()
            .unwrap()
            .ready_for_authority
    );
    assert!(!stale_a.expansions[0].ready_for_authority);
    let inventory = snapshot.answer_at(UnderstandingQuery::Inventory, read_at);
    assert!(!inventory.expansions[0].ready_for_authority);
    assert!(snapshot.expansions[0].ready_for_authority); // snapshot is history

    // A sibling with same descriptor but a DIFFERENT entity cannot revive A.
    let mut c = pressure(3, 0.6, 2);
    c.entity = EntityId(3);
    c.observed_host_ns = now;
    c.expires_host_ns = now + 5_000_000_000;
    assert_eq!(runtime.ingest(&permit, c, now), IngestDisposition::Inserted);
    let mut sibling_snapshot = (*runtime.publish_cycle(now)).clone();
    sibling_snapshot.expansions = snapshot.expansions.clone();
    assert!(
        !sibling_snapshot
            .answer_at(
                UnderstandingQuery::ExplainExpansion { candidate_id: 779 },
                read_at
            )
            .expansion_lineage
            .unwrap()
            .ready_for_authority
    );
}

#[test]
fn t13_t14_empty_projection_never_counts_as_current_machine_context() {
    let world = identity(2).world;
    let now = 70_000_000_000;
    let mut projection = UnderstandingProjection::new(identity(2));
    assert!(!projection.accepted_for(world, now));
    projection.slots[7] = Some(ProjectionCell {
        value: 0.4,
        unit: Unit::Fraction,
        quality: ObservationQuality::Direct,
        expires_host_ns: now + 1_000_000_000,
    });
    assert!(projection.accepted_for(world, now));
    assert!(!projection.accepted_for(world, now + 1_000_000_000));
    assert!(!projection.accepted_for(identity(3).world, now));
    projection.slots[7] = None;
    assert!(!projection.accepted_for(world, now));
}

#[test]
fn t08_owner_publication_cannot_renew_derived_cost_projection_ttl() {
    let (mut runtime, _permit) = machine();
    let world_at = 50_000_000_000;
    advance(&mut runtime, 2, world_at); // Real accepted world input; p95=43ms.
    let observed = runtime.snapshot();
    let derived_cost = observed.projection.slots[7].expect("observed rolling p95 cost");
    assert_eq!(derived_cost.quality, ObservationQuality::Derived);
    assert_eq!(derived_cost.expires_host_ns, world_at + 1_000_000_000);

    let early_at = world_at + 250_000_000;
    let early = runtime.publish_owner_only(early_at, world_at);
    assert_eq!(early.watermark_ns, world_at);
    assert_eq!(
        early.projection.slots[7]
            .expect("still within original TTL")
            .expires_host_ns,
        derived_cost.expires_host_ns
    );
    for cell in early.projection.slots.iter().flatten() {
        assert!(cell.expires_host_ns <= world_at + 1_000_000_000);
    }

    // Administrative metadata at T+2s is not a new sensory cycle.
    let late_at = world_at + 2_000_000_000;
    let late = runtime.publish_owner_only(late_at, world_at);
    assert_eq!(late.watermark_ns, world_at);
    assert!(late.projection.slots.iter().all(Option::is_none));
    assert!(!late.projection.accepted_for(identity(2).world, late_at));
    assert_eq!(late.projection.promoted_interval_width, None);
    assert!(std::sync::Arc::ptr_eq(&late, &runtime.snapshot()));
    assert_eq!(observed.watermark_ns, world_at); // historical Arc unmodified
    assert_eq!(observed.projection.slots[7], Some(derived_cost));

    // A genuinely fresh observation may create a new Direct cycle-cost cell.
    let new_world = world_at + 3_000_000_000;
    advance(&mut runtime, 3, new_world);
    let recovered = runtime.snapshot();
    assert_eq!(recovered.watermark_ns, new_world);
    assert!(recovered
        .projection
        .accepted_for(identity(3).world, new_world));
    assert_eq!(
        recovered.projection.slots[7]
            .expect("new sample")
            .expires_host_ns,
        new_world + 1_000_000_000
    );
}

#[test]
fn t01_t05_owner_only_republish_cannot_reanimate_expired_direct_inventory() {
    for partial in [false, true] {
        let (mut runtime, permit) = machine();
        let observed_at = 40_000_000_000;
        advance(&mut runtime, 2, observed_at);

        let mut derived = pressure(1, 0.2, 2);
        derived.entity = EntityId(2);
        derived.quality = ObservationQuality::Derived;
        derived.observed_host_ns = observed_at;
        derived.expires_host_ns = observed_at + 8_000_000_000;
        assert_eq!(
            runtime.ingest(&permit, derived, observed_at),
            IngestDisposition::Inserted
        );

        let mut process = pressure(2, 0.3, 2);
        process.entity_kind = EntityKind::ProcessInstance;
        process.descriptor = DESC_PROCESS_CPU;
        process.observed_host_ns = observed_at;
        process.expires_host_ns = observed_at + 1_000_000_000;
        assert_eq!(
            runtime.ingest(&permit, process, observed_at),
            IngestDisposition::Inserted
        );
        runtime.set_source_census(SourceId(1), 1, observed_at);
        if partial {
            runtime.mark_partial_source(SourceId(1), observed_at);
        }
        let before = runtime.publish_cycle(observed_at);
        assert_eq!(
            before.coverage.get(&SourceId(1)),
            Some(if partial {
                &SourceStatus::Partial
            } else {
                &SourceStatus::Verified
            })
        );
        assert_eq!(before.source_census[&SourceId(1)].observed_entities, 1);
        assert!(before.projection.slots[1].unwrap().value > 0.0);

        // A previously published immutable snapshot is still historical,
        // but its within-5s CURRENT query must honor the shorter fact TTL.
        let read_at = observed_at + 2_000_000_000;
        let historical = before.answer_at(UnderstandingQuery::Inventory, read_at);
        assert!(!historical
            .entities
            .iter()
            .any(|node| node.id == EntityId(1)));
        assert!(historical
            .entities
            .iter()
            .any(|node| node.id == EntityId(2)));
        assert_eq!(historical.total_entities, 1);
        assert_eq!(
            historical.coverage.get(&SourceId(1)),
            Some(&SourceStatus::Stale)
        );
        assert_eq!(
            historical.source_census[&SourceId(1)].observed_at_host_ns,
            observed_at
        ); // Explicitly dated prior sample, not a new census.
        let page = before.answer_at(
            UnderstandingQuery::InventoryPage {
                after: None,
                limit: 1,
            },
            read_at,
        );
        assert_eq!(page.entities.len(), 1);
        assert_eq!(page.entities[0].id, EntityId(2));
        assert_eq!(page.next_cursor, None);
        let explained = before.answer_at(
            UnderstandingQuery::ExplainEntity {
                entity: EntityId(1),
                max_hops: 2,
            },
            read_at,
        );
        assert!(explained.entities.is_empty());
        assert!(explained.answer.claims.is_empty());

        // No world tick, begin_cycle or second source reading: only the
        // observational owner publishes later metadata after Direct's TTL.
        let republished_at = observed_at + 2_000_000_000;
        let after = runtime.publish_cycle(republished_at);
        assert_eq!(after.identity, before.identity);
        assert_eq!(after.episodes, before.episodes);
        assert_eq!(after.coverage.get(&SourceId(1)), Some(&SourceStatus::Stale));
        assert_eq!(after.projection.slots[1].unwrap().value, 0.0);
        assert_eq!(after.source_census[&SourceId(1)].observed_entities, 0);
        assert_eq!(after.source_census[&SourceId(1)].expected_entities, 1);
        assert_eq!(
            after.source_census[&SourceId(1)].observed_at_host_ns,
            observed_at
        );
        assert!(!after.entities.iter().any(|node| node.id == EntityId(1)));
        assert!(after.entities.iter().any(|node| node.id == EntityId(2)));
        let reply = after.answer_at(UnderstandingQuery::Inventory, republished_at);
        assert!(!reply.entities.iter().any(|node| node.id == EntityId(1)));
        assert!(reply.answer.claims.iter().all(|claim| {
            claim.entity != Some(EntityId(1)) && claim.quality != ObservationQuality::Direct
        }));
        assert!(runtime
            .answer(UnderstandingQuery::Inventory)
            .claims
            .iter()
            .all(|claim| claim.entity != Some(EntityId(1))));
        let health = MachineUnderstandingHealth::from_snapshot(&after);
        assert_eq!(health.sources_verified, 0);
        assert_eq!(health.sources_partial, 0);
        assert_eq!(health.direct_descriptor_coverage, Some(0.0));

        // New genuine Direct is the only event restoring verified grade.
        let mut renewed = pressure(3, 0.4, 2);
        renewed.entity_kind = EntityKind::ProcessInstance;
        renewed.descriptor = DESC_PROCESS_CPU;
        renewed.observed_host_ns = republished_at;
        renewed.expires_host_ns = republished_at + 1_000_000_000;
        assert_eq!(
            runtime.ingest(&permit, renewed, republished_at),
            IngestDisposition::Inserted
        );
        let recovered = runtime.publish_cycle(republished_at);
        assert_eq!(
            recovered.coverage.get(&SourceId(1)),
            Some(&SourceStatus::Verified)
        );
        assert_eq!(recovered.source_census[&SourceId(1)].observed_entities, 1);
        assert_eq!(recovered.entities.len(), 2);
    }
}

#[test]
fn g01_g04_source_grade_requires_live_direct_even_with_later_derived_sibling() {
    for partial in [false, true] {
        let (mut runtime, permit) = machine();
        let now = 20_000_000_000;
        advance(&mut runtime, 2, now);

        let mut derived = pressure(1, 0.2, 2);
        derived.entity = EntityId(2);
        derived.quality = ObservationQuality::Derived;
        derived.observed_host_ns = now;
        derived.expires_host_ns = now + 8_000_000_000;
        assert_eq!(
            runtime.ingest(&permit, derived, now),
            IngestDisposition::Inserted
        );

        let mut direct = pressure(2, 0.3, 2);
        direct.observed_host_ns = now;
        direct.expires_host_ns = now + 1_000_000_000;
        assert_eq!(
            runtime.ingest(&permit, direct, now),
            IngestDisposition::Inserted
        );
        if partial {
            runtime.mark_partial_source(SourceId(1), now);
        }
        let before = runtime.publish_cycle(now);
        assert_eq!(
            before.coverage.get(&SourceId(1)),
            Some(if partial {
                &SourceStatus::Partial
            } else {
                &SourceStatus::Verified
            })
        );

        // The only DIRECT observation expires, while a later-expiring
        // non-direct sibling remains. The prior source grade was once real,
        // but cannot remain a *current* verified/partial observation.
        let after_at = now + 2_000_000_000;
        let after = runtime.advance(UnderstandingCycleInput {
            identity: identity(3),
            now_host_ns: after_at,
            workload: WorkloadClass::Idle,
            cycle_p95_ms: None,
            optional_work_allowed: false,
        });
        assert_eq!(after.coverage.get(&SourceId(1)), Some(&SourceStatus::Stale));
        assert!(after.query_claims.iter().any(|claim| {
            claim.entity == Some(EntityId(2)) && claim.quality == ObservationQuality::Derived
        }));
        let health = MachineUnderstandingHealth::from_snapshot(&after);
        assert_eq!(health.sources_verified, 0);
        assert_eq!(health.sources_partial, 0);
        assert_eq!(health.sources_unavailable, 1);

        // A genuinely fresh DIRECT fact is the only way back to Verified.
        let mut recovered = pressure(3, 0.4, 3);
        recovered.observed_host_ns = after_at;
        recovered.expires_host_ns = after_at + 1_000_000_000;
        assert_eq!(
            runtime.ingest(&permit, recovered, after_at),
            IngestDisposition::Inserted
        );
        assert_eq!(
            runtime.publish_cycle(after_at).coverage.get(&SourceId(1)),
            Some(&SourceStatus::Verified)
        );
    }
}

#[test]
fn i01_i05_partial_grade_requires_current_live_direct_and_true_owner_scope() {
    let (mut runtime, permit) = machine();
    let source = SourceId(1);
    let now = 40_000_000_000;
    advance(&mut runtime, 2, now);

    // A registered producer and a successful zero census do not prove that
    // a particular direct service/process entity was actually observed.
    runtime.set_source_census(source, 0, now);
    runtime.mark_partial_source(source, now);
    runtime.mark_partial_source(source, 0);
    let without_fact = runtime.publish_cycle(now);
    assert_eq!(
        without_fact.coverage.get(&source),
        Some(&SourceStatus::ProducerSilent)
    );
    assert_eq!(
        MachineUnderstandingHealth::from_snapshot(&without_fact).sources_partial,
        0
    );
    assert_eq!(
        without_fact
            .source_census
            .get(&source)
            .unwrap()
            .expected_entities,
        0
    );

    let mut derived = pressure(1, 0.2, 2);
    derived.entity = EntityId(2);
    derived.quality = ObservationQuality::Derived;
    derived.observed_host_ns = now;
    derived.expires_host_ns = now + 8_000_000_000;
    assert_eq!(
        runtime.ingest(&permit, derived, now),
        IngestDisposition::Inserted
    );
    runtime.mark_partial_source(source, now);
    assert_eq!(
        runtime.publish_cycle(now).coverage.get(&source),
        Some(&SourceStatus::Stale)
    );
    let mut missing = pressure(2, 0.3, 2);
    missing.entity = EntityId(3);
    missing.quality = ObservationQuality::Unavailable;
    missing.value = None;
    missing.observed_host_ns = now;
    missing.expires_host_ns = now + 8_000_000_000;
    assert_eq!(
        runtime.ingest(&permit, missing, now),
        IngestDisposition::Inserted
    );
    runtime.mark_partial_source(source, now);
    assert_eq!(
        runtime.publish_cycle(now).coverage.get(&source),
        Some(&SourceStatus::Stale)
    );

    let mut direct = pressure(3, 0.4, 2);
    direct.entity = EntityId(4);
    direct.observed_host_ns = now;
    direct.expires_host_ns = now + 1_000_000_000;
    assert_eq!(
        runtime.ingest(&permit, direct, now),
        IngestDisposition::Inserted
    );
    runtime.mark_partial_source(source, now);
    assert_eq!(
        runtime.publish_cycle(now).coverage.get(&source),
        Some(&SourceStatus::Partial)
    );
    assert_eq!(
        MachineUnderstandingHealth::from_snapshot(&runtime.snapshot()).sources_partial,
        1
    );

    // Once Direct expires, a lingering Derived/Unavailable cannot keep
    // Partial source-level authority despite still being in the fact store.
    advance(&mut runtime, 3, now + 2_000_000_000);
    runtime.mark_partial_source(source, now + 2_000_000_000);
    assert_eq!(
        runtime
            .publish_cycle(now + 2_000_000_000)
            .coverage
            .get(&source),
        Some(&SourceStatus::Stale)
    );
    // Re-registration changes the producer generation, and a raw census
    // from the old generation may not revive the source.
    let replacement = runtime
        .authorize_source(source, 2, 1, &[DESC_PRESSURE], true)
        .unwrap();
    runtime.mark_partial_source(source, now + 2_000_000_000);
    assert_eq!(
        runtime
            .publish_cycle(now + 2_000_000_000)
            .coverage
            .get(&source),
        Some(&SourceStatus::ProducerSilent)
    );
    let mut renewed = pressure(4, 0.5, 3);
    renewed.source_generation = 2;
    renewed.observed_host_ns = now + 2_000_000_000;
    renewed.expires_host_ns = now + 3_000_000_000;
    assert_eq!(
        runtime.ingest(&replacement, renewed, now + 2_000_000_000),
        IngestDisposition::Inserted
    );
    runtime.mark_unavailable_source(source, SourceStatus::Disabled);
    runtime.mark_partial_source(source, now + 2_000_000_000);
    assert_eq!(
        runtime
            .publish_cycle(now + 2_000_000_000)
            .coverage
            .get(&source),
        Some(&SourceStatus::Disabled)
    );
    runtime.mark_unavailable_source(source, SourceStatus::PermissionDenied);
    runtime.mark_partial_source(source, now + 2_000_000_000);
    assert_eq!(
        runtime
            .publish_cycle(now + 2_000_000_000)
            .coverage
            .get(&source),
        Some(&SourceStatus::PermissionDenied)
    );

    runtime.set_source_census(source, 20, now + 2_000_000_000);
    runtime.mark_producer_silent(source, now + 2_000_000_001);
    let failed = runtime.publish_cycle(now + 2_000_000_001);
    assert_eq!(
        failed.coverage.get(&source),
        Some(&SourceStatus::ProducerSilent)
    );
    assert!(!failed.source_census.contains_key(&source));
}

#[test]
fn g05_confirmed_technical_producer_silence_purges_prior_live_direct_claim() {
    let mut runtime = MachineUnderstandingRuntime::new(identity(1), origin());
    let permit = runtime
        .authorize_source(SourceId(7), 1, 1, &[DESC_CONSOLE_SESSION], true)
        .unwrap();
    let now = 15_000_000_000;
    advance(&mut runtime, 2, now);
    let direct = MachineFact {
        id: FactId(1),
        identity: identity(2),
        entity: EntityId(2),
        entity_kind: EntityKind::Session,
        descriptor: DESC_CONSOLE_SESSION,
        source: SourceId(7),
        source_generation: 1,
        sequence: 1,
        observed_host_ns: now,
        expires_host_ns: now + 10_000_000_000,
        value: Some(FactValue::State { value: 1 }),
        quality: ObservationQuality::Direct,
        confidence: 1.0,
        evidence: None,
    };
    assert_eq!(
        runtime.ingest(&permit, direct.clone(), now),
        IngestDisposition::Inserted
    );
    assert!(runtime
        .publish_cycle(now)
        .answer_at(UnderstandingQuery::Inventory, now)
        .answer
        .claims
        .iter()
        .any(|claim| claim.descriptor == Some(DESC_CONSOLE_SESSION)));
    runtime.mark_producer_silent(SourceId(7), now + 1);
    let without = runtime.publish_cycle(now + 1);
    assert_eq!(
        without.coverage.get(&SourceId(7)),
        Some(&SourceStatus::ProducerSilent)
    );
    assert!(!without
        .answer_at(UnderstandingQuery::Inventory, now + 1)
        .answer
        .claims
        .iter()
        .any(|claim| claim.descriptor == Some(DESC_CONSOLE_SESSION)));
    // The permit itself was not revoked: an actual later direct reading
    // may recover, but an old synthetic/last-known claim cannot.
    let recovered = MachineFact {
        id: FactId(2),
        sequence: 2,
        observed_host_ns: now + 2,
        expires_host_ns: now + 5_000_000_000,
        ..direct
    };
    assert_eq!(
        runtime.ingest(&permit, recovered, now + 2),
        IngestDisposition::Inserted
    );
    assert_eq!(
        runtime.publish_cycle(now + 2).coverage.get(&SourceId(7)),
        Some(&SourceStatus::Verified)
    );
}

#[test]
fn partial_process_census_and_high_entity_ids_have_faithful_queries() {
    let (mut runtime, permit) = machine();
    advance(&mut runtime, 2, 10_000_000);
    for index in 0..48_u64 {
        let mut fact = pressure(index + 1, 0.2, 2);
        fact.entity = EntityId(100 + index);
        fact.descriptor = DESC_PROCESS_MEMORY;
        fact.entity_kind = EntityKind::ProcessInstance;
        fact.value = Some(FactValue::Count {
            value: 30_000 + index,
        });
        fact.observed_host_ns = 10_000_000;
        fact.expires_host_ns = 5_010_000_000;
        assert_eq!(
            runtime.ingest(&permit, fact, 10_000_000),
            IngestDisposition::Inserted
        );
    }
    runtime.set_source_census(SourceId(1), 500, 10_000_000);
    let snap = runtime.advance(UnderstandingCycleInput {
        identity: identity(3),
        now_host_ns: 11_000_000,
        workload: WorkloadClass::Other,
        cycle_p95_ms: None,
        optional_work_allowed: false,
    });
    assert_eq!(
        snap.coverage.get(&SourceId(1)),
        Some(&SourceStatus::Partial)
    );
    let census = snap.source_census.get(&SourceId(1)).unwrap();
    assert_eq!(census.observed_entities, 48);
    assert_eq!(census.expected_entities, 500);
    let reply = snap.answer(UnderstandingQuery::ExplainEntity {
        entity: EntityId(147),
        max_hops: 0,
    });
    assert_eq!(reply.answer.claims.len(), 1);
    assert_eq!(reply.answer.claims[0].entity, Some(EntityId(147)));
    assert_eq!(reply.answer.claims[0].unit, Some(Unit::Bytes));
    assert_eq!(reply.answer.claims[0].source_generation, Some(1));
    assert!(snap
        .answer(UnderstandingQuery::KnowledgeGaps)
        .answer
        .missing
        .contains(&CoverageGap::PartialInventory));
    let first_page = snap.answer(UnderstandingQuery::InventoryPage {
        after: None,
        limit: 8,
    });
    assert_eq!(first_page.entities.len(), 8);
    let cursor = first_page.next_cursor.expect("additional process entities");
    let second_page = snap.answer(UnderstandingQuery::InventoryPage {
        after: Some(cursor),
        limit: 8,
    });
    assert_eq!(second_page.entities.len(), 8);
    assert!(second_page.entities[0].id > cursor);
    let fact_id = second_page.answer.claims[0].fact.unwrap();
    let trace = snap.answer(UnderstandingQuery::ExplainClaim { fact: fact_id });
    assert_eq!(trace.answer.claims.len(), 1);
    assert_eq!(trace.answer.claims[0].unit, Some(Unit::Bytes));
}

#[test]
fn parent_relationship_query_returns_multiple_verified_children() {
    let (mut runtime, permit) = machine();
    advance(&mut runtime, 2, 10_000_000);
    for (sequence, entity) in [(1, EntityId(10)), (2, EntityId(11)), (3, EntityId(12))] {
        let mut fact = pressure(sequence, 0.2, 2);
        fact.entity = entity;
        fact.descriptor = DESC_PROCESS_MEMORY;
        fact.entity_kind = EntityKind::ProcessInstance;
        fact.value = Some(FactValue::Count { value: 123 });
        fact.observed_host_ns = 10_000_000;
        fact.expires_host_ns = 5_010_000_000;
        assert_eq!(
            runtime.ingest(&permit, fact, 10_000_000),
            IngestDisposition::Inserted
        );
    }
    for (sequence, target) in [(4, EntityId(11)), (5, EntityId(12))] {
        let mut fact = pressure(sequence, 0.2, 2);
        fact.entity = EntityId(10);
        fact.descriptor = DESC_PARENT;
        fact.entity_kind = EntityKind::ProcessInstance;
        fact.value = Some(FactValue::Relation {
            target,
            relation: RelationKind::ParentOf,
        });
        fact.observed_host_ns = 10_000_000;
        fact.expires_host_ns = 5_010_000_000;
        assert!(matches!(
            runtime.ingest(&permit, fact, 10_000_000),
            IngestDisposition::Updated | IngestDisposition::Inserted
        ));
    }
    let snapshot = runtime.advance(UnderstandingCycleInput {
        identity: identity(3),
        now_host_ns: 11_000_000,
        workload: WorkloadClass::Other,
        cycle_p95_ms: None,
        optional_work_allowed: false,
    });
    let reply = snapshot.answer(UnderstandingQuery::ExplainEntity {
        entity: EntityId(10),
        max_hops: 1,
    });
    assert_eq!(reply.relations.len(), 2);
    assert!(reply.relations.iter().any(|rel| rel.to == EntityId(11)));
    assert!(reply.relations.iter().any(|rel| rel.to == EntityId(12)));
    let parent_claims_before = reply
        .answer
        .claims
        .iter()
        .filter(|claim| claim.descriptor == Some(DESC_PARENT))
        .count();
    assert_eq!(
        parent_claims_before, 2,
        "both parentage facts must be independently addressable"
    );

    // A child leaves the verified process census while its parent and sibling
    // remain. Neither a dangling relation edge nor a dangling fact may claim
    // that the departed process still depends on its old parent.
    runtime.invalidate_entity(SourceId(1), EntityId(11), 12_000_000);
    let after = runtime.advance(UnderstandingCycleInput {
        identity: identity(4),
        now_host_ns: 13_000_000,
        workload: WorkloadClass::Other,
        cycle_p95_ms: None,
        optional_work_allowed: false,
    });
    let answer = after.answer(UnderstandingQuery::ExplainEntity {
        entity: EntityId(10),
        max_hops: 1,
    });
    assert_eq!(answer.relations.len(), 1);
    assert_eq!(answer.relations[0].to, EntityId(12));
    let targets = answer
        .answer
        .claims
        .iter()
        .filter_map(|claim| match &claim.value {
            Some(FactValue::Relation { target, .. }) => Some(*target),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(targets, vec![EntityId(12)]);
    assert!(!answer.entities.iter().any(|node| node.id == EntityId(11)));
}

#[test]
fn process_series_from_old_daemon_cannot_fill_new_epoch_predictor_capacity() {
    let (mut runtime, permit) = machine();
    advance(&mut runtime, 2, 10_000_000);
    for i in 1..=16_u64 {
        let mut fact = pressure(i, 0.2, 2);
        fact.entity = process_instance_id(42, i as u32, i + 1).unwrap();
        fact.entity_kind = EntityKind::ProcessInstance;
        fact.observed_host_ns = 10_000_000;
        fact.expires_host_ns = 5_010_000_000;
        assert_eq!(
            runtime.ingest(&permit, fact, 10_000_000),
            IngestDisposition::Inserted
        );
    }
    let checkpoint = MachineUnderstandingCheckpoint::capture(&runtime);
    let mut next_identity = identity(1);
    next_identity.world.daemon_epoch = 43;
    let mut restored = MachineUnderstandingRuntime::new(next_identity, origin());
    checkpoint.restore_into(&mut restored).unwrap();
    let new_permit = restored
        .authorize_source(SourceId(1), 1, 1, &[DESC_PRESSURE], true)
        .unwrap();
    restored.advance(UnderstandingCycleInput {
        identity: next_identity,
        now_host_ns: 100_000_000,
        workload: WorkloadClass::Other,
        cycle_p95_ms: None,
        optional_work_allowed: true,
    });
    for i in 1..=2_u64 {
        let mut fact = pressure(i, 0.25, 1);
        fact.entity = process_instance_id(43, 999, 123).unwrap();
        fact.entity_kind = EntityKind::ProcessInstance;
        fact.identity = next_identity;
        fact.observed_host_ns = 100_000_000 + i * 1_000_000;
        fact.expires_host_ns = fact.observed_host_ns + 5_000_000_000;
        assert!(matches!(
            restored.ingest(&new_permit, fact.clone(), fact.observed_host_ns),
            IngestDisposition::Inserted | IngestDisposition::Updated
        ));
    }
    let snapshot = restored.advance(UnderstandingCycleInput {
        identity: next_identity,
        now_host_ns: 103_000_000,
        workload: WorkloadClass::Other,
        cycle_p95_ms: None,
        optional_work_allowed: true,
    });
    assert_eq!(snapshot.forecasts.len(), 1);
}

#[test]
fn r51_owner_context_boundary_censors_forecast_without_intervening_series_sample() {
    for changed_class in [true, false] {
        let (mut runtime, permit) = machine();
        advance(&mut runtime, 2, 1_000_000_000);
        let mut first = pressure(1, 0.3, 2);
        first.observed_host_ns = 1_000_000_000;
        first.expires_host_ns = 6_000_000_000;
        assert_eq!(
            runtime.ingest(&permit, first, 1_000_000_000),
            IngestDisposition::Inserted
        );
        runtime.publish_cycle(1_000_000_000);
        advance(&mut runtime, 3, 1_100_000_000);
        let mut second = pressure(2, 0.4, 3);
        second.observed_host_ns = 1_100_000_000;
        second.expires_host_ns = 6_100_000_000;
        assert_eq!(
            runtime.ingest(&permit, second, 1_100_000_000),
            IngestDisposition::Updated
        );
        runtime.publish_cycle(1_100_000_000);
        assert_eq!(runtime.snapshot().forecasts.len(), 1);
        let mut changed_id = identity(4);
        if !changed_class {
            changed_id.world.workload_id = 2;
        }
        runtime.advance(UnderstandingCycleInput {
            identity: changed_id,
            now_host_ns: 1_200_000_000,
            workload: if changed_class {
                WorkloadClass::Media
            } else {
                WorkloadClass::Other
            },
            cycle_p95_ms: None,
            optional_work_allowed: true,
        });
        assert!(
            runtime.snapshot().forecasts.is_empty(),
            "the old target must be censored before reentry"
        );
        advance(&mut runtime, 5, 2_100_000_000);
        let mut target = pressure(3, 0.55, 5);
        target.observed_host_ns = 2_100_000_000;
        target.expires_host_ns = 7_100_000_000;
        assert_eq!(
            runtime.ingest(&permit, target, 2_100_000_000),
            IngestDisposition::Updated
        );
        let back = runtime.publish_cycle(2_100_000_000);
        assert_eq!(
            back.self_model.forecast_resolved, 0,
            "an owner-seen intermediate context makes the old forecast invalid"
        );
        assert_eq!(back.forecast_scores[0].independent_holdout, 0);
        // A NEW prediction issued from a new, typed Direct observation may
        // resolve at its own prospective horizon without the old future label.
        let mut fourth = pressure(4, 0.65, 6);
        fourth.observed_host_ns = 3_100_000_000;
        fourth.expires_host_ns = 8_100_000_000;
        advance(&mut runtime, 6, 3_100_000_000);
        assert_eq!(
            runtime.ingest(&permit, fourth, 3_100_000_000),
            IngestDisposition::Updated
        );
        let restored = runtime.publish_cycle(3_100_000_000);
        assert_eq!(restored.self_model.forecast_resolved, 1);
        assert!(!restored.evolutionary_readiness.causal_benefit_verified);
    }
}

#[test]
fn fixed_horizon_censors_missing_outcomes_and_pause_cannot_skip_an_outcome() {
    let (mut runtime, permit) = machine();
    advance(&mut runtime, 2, 1_000_000_000);
    let mut first = pressure(1, 0.3, 2);
    first.observed_host_ns = 1_000_000_000;
    first.expires_host_ns = 6_000_000_000;
    assert_eq!(
        runtime.ingest(&permit, first, 1_000_000_000),
        IngestDisposition::Inserted
    );
    advance(&mut runtime, 3, 1_100_000_000);
    let mut early = pressure(2, 0.7, 3);
    early.observed_host_ns = 1_100_000_000;
    early.expires_host_ns = 6_100_000_000;
    assert_eq!(
        runtime.ingest(&permit, early, 1_100_000_000),
        IngestDisposition::Updated
    );
    let pending = runtime.advance(UnderstandingCycleInput {
        identity: identity(4),
        now_host_ns: 1_200_000_000,
        workload: WorkloadClass::Other,
        cycle_p95_ms: None,
        optional_work_allowed: true,
    });
    assert_eq!(pending.self_model.forecast_resolved, 0);
    assert_eq!(pending.forecasts.len(), 1);
    assert_eq!(pending.forecasts[0].target_at_ns, 2_100_000_000);

    let mut before_window = pressure(3, 0.6, 4);
    before_window.observed_host_ns = 1_200_000_000;
    before_window.expires_host_ns = 6_200_000_000;
    assert_eq!(
        runtime.ingest(&permit, before_window, 1_200_000_000),
        IngestDisposition::Updated
    );
    advance(&mut runtime, 5, 1_300_000_000);
    assert_eq!(runtime.snapshot().self_model.forecast_resolved, 0);

    let mut target = pressure(4, 0.25, 5);
    target.observed_host_ns = 2_100_000_000;
    target.expires_host_ns = 7_100_000_000;
    assert_eq!(
        runtime.ingest(&permit, target, 2_100_000_000),
        IngestDisposition::Updated
    );
    advance(&mut runtime, 6, 2_110_000_000);
    assert_eq!(runtime.snapshot().self_model.forecast_resolved, 1);

    // An actual intermediate outcome arrives while optional learning is
    // parked; the first post-pause sample cannot resolve the old forecast.
    runtime.advance(UnderstandingCycleInput {
        identity: identity(7),
        now_host_ns: 2_200_000_000,
        workload: WorkloadClass::Other,
        cycle_p95_ms: None,
        optional_work_allowed: false,
    });
    let mut parked = pressure(5, 0.9, 7);
    parked.observed_host_ns = 2_200_000_000;
    parked.expires_host_ns = 7_200_000_000;
    assert_eq!(
        runtime.ingest(&permit, parked, 2_200_000_000),
        IngestDisposition::Updated
    );
    advance(&mut runtime, 8, 3_100_000_000);
    let mut resume = pressure(6, 0.3, 8);
    resume.observed_host_ns = 3_100_000_000;
    resume.expires_host_ns = 8_100_000_000;
    assert_eq!(
        runtime.ingest(&permit, resume, 3_100_000_000),
        IngestDisposition::Updated
    );
    advance(&mut runtime, 9, 3_110_000_000);
    assert_eq!(runtime.snapshot().self_model.forecast_resolved, 1);
    assert_eq!(runtime.snapshot().self_model.verified_benefit, None);
}

#[test]
fn churn_evicts_old_ephemeral_predictors_without_blocking_new_ones() {
    let (mut runtime, permit) = machine();
    advance(&mut runtime, 2, 10_000_000);
    for seq in 1..=17_u64 {
        let mut fact = pressure(seq, 0.28, 2);
        fact.entity = process_instance_id(42, seq as u32, 100).unwrap();
        fact.entity_kind = EntityKind::ProcessInstance;
        fact.observed_host_ns = 10_000_000 + seq;
        fact.expires_host_ns = 5_010_000_000 + seq;
        assert_eq!(
            runtime.ingest(&permit, fact.clone(), fact.observed_host_ns),
            IngestDisposition::Inserted
        );
    }
    advance(&mut runtime, 3, 20_000_000);
    let scores = &runtime.snapshot().forecast_scores;
    // 14 non-core model slots; two slots remain reserved for independently
    // observed native Source6 pressure and Mach CPU. The three oldest
    // uncommitted process series are evictable without destroying pending
    // prospective windows or expanding the original total model budget.
    assert_eq!(scores.len(), 14);
    assert!(!scores
        .iter()
        .any(|s| { s.entity == process_instance_id(42, 1, 100).unwrap() }));
    assert!(scores
        .iter()
        .any(|s| { s.entity == process_instance_id(42, 17, 100).unwrap() }));
    assert_eq!(runtime.snapshot().self_model.predictor_evictions, 3);
}

#[test]
fn prospective_declarative_candidate_executes_holdout_canary_without_self_authorizing() {
    // Synthetic independent episode fixture: demonstrates the bounded
    // research pipeline, not a verified benefit on the user's machine.
    let (mut runtime, permit) = machine();
    let mut sample = 0_u64;
    let mut timestamp = 0_u64;
    let mut last_workload = WorkloadClass::Idle;
    // Realistic continuous sampling: each distinct 36s activity episode
    // contains paired 1s observations, with 3s or less between observations.
    // Merely flipping workload tags every second is autocorrelated and, more
    // importantly, censors forecasts issued in the previous workload.
    for episode in 1..=3_600_u64 {
        let workload = match episode % 3 {
            0 => WorkloadClass::Idle,
            1 => WorkloadClass::Compiling,
            _ => WorkloadClass::Browsing,
        };
        last_workload = workload;
        for pair in 0..9_u64 {
            for offset in 0..2_u64 {
                sample += 1;
                let revision = sample + 1;
                timestamp = ((episode - 1) * 36 + pair * 4 + offset + 1) * 1_000_000_000;
                runtime.advance(UnderstandingCycleInput {
                    identity: identity(revision),
                    now_host_ns: timestamp,
                    workload,
                    cycle_p95_ms: None,
                    optional_work_allowed: true,
                });
                let mut fact = pressure(sample, if sample % 2 == 0 { 0.8 } else { 0.2 }, revision);
                fact.observed_host_ns = timestamp;
                fact.expires_host_ns = timestamp + 5_000_000_000;
                assert!(matches!(
                    runtime.ingest(&permit, fact, timestamp),
                    IngestDisposition::Inserted | IngestDisposition::Updated
                ));
            }
        }
    }
    let snap = runtime.advance(UnderstandingCycleInput {
        identity: identity(sample + 2),
        now_host_ns: timestamp + 100_000_000,
        workload: last_workload,
        cycle_p95_ms: None,
        optional_work_allowed: true,
    });
    let candidate = snap
        .expansions
        .iter()
        .find(|candidate| candidate.descriptor == DESC_PRESSURE)
        .expect("prospective shadow must discover an evaluable candidate");
    assert_eq!(candidate.kind, ExpansionKind::Predictor);
    assert!(candidate.evaluations > 500);
    assert!(candidate.holdout_outcomes >= 500);
    assert_eq!(candidate.manifest.inputs, vec![DESC_PRESSURE]);
    assert!(matches!(
        candidate.stage,
        ExpansionStage::Canary | ExpansionStage::Rejected | ExpansionStage::Quarantined
    ));
    assert_eq!(snap.projection.promoted_interval_width, None);
    assert_eq!(snap.self_model.verified_benefit, None);
    assert!(snap.forecast_scores.iter().all(|score| !score.promoted));
}

#[cfg(unix)]
#[test]
fn checkpoint_store_rejects_symlink_directory_without_following_it() {
    use std::os::unix::fs::symlink;
    let (runtime, _) = machine();
    let parent = std::env::temp_dir();
    let target = parent.join(format!("apollo-um-target-{}", std::process::id()));
    let link = parent.join(format!("apollo-um-link-{}", std::process::id()));
    std::fs::create_dir_all(&target).unwrap();
    let _ = std::fs::remove_file(&link);
    symlink(&target, &link).unwrap();
    let store = UnderstandingStore::new(&link);
    assert!(store.save(&runtime).is_err());
    assert!(store.load(origin()).is_err());
    assert!(!target.join("checkpoint.json").exists());
    std::fs::remove_file(&link).unwrap();
    let _ = std::fs::remove_dir_all(&target);
}

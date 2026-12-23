//! End-to-end Direct/Proxy ingress -> immutable owner -> technical query.
//! No synthetic fixture is accepted as task or cross-machine evidence.

use apollo_engine::engine::machine_understanding::*;
use apollo_engine::engine::world_state::WorldIdentity;

fn identity(revision: u64) -> UnderstandingIdentity {
    UnderstandingIdentity::new(WorldIdentity {
        daemon_epoch: 123,
        revision,
        workload_id: 777,
        capability_revision: 1,
        thermal_revision: 1,
        process_revision: 1,
        session_revision: 1,
        kill_switch: false,
        sleeping: false,
    })
}

fn make_fact(
    source: SourceId,
    descriptor: DescriptorId,
    quality: ObservationQuality,
    sequence: u64,
    at: u64,
) -> MachineFact {
    MachineFact {
        id: FactId(sequence),
        identity: identity(2),
        entity: EntityId(if source.0 == 1 { 100 } else { 1 }),
        entity_kind: if source.0 == 1 {
            EntityKind::ProcessInstance
        } else if descriptor == DESC_APOLLO_CYCLE {
            EntityKind::ApolloComponent
        } else {
            EntityKind::Host
        },
        descriptor,
        source,
        source_generation: 1,
        sequence,
        observed_host_ns: at,
        expires_host_ns: at + 5_000_000_000,
        value: Some(if descriptor == DESC_PROCESS_MEMORY {
            FactValue::Count {
                value: 128 * 1024 * 1024,
            }
        } else {
            FactValue::Scalar { value: 0.5 }
        }),
        quality,
        confidence: 1.0,
        evidence: None,
    }
}

#[test]
fn r38_r44_real_ingress_to_owner_readiness_never_fabricates_task_host_or_causal_benefit() {
    let mut runtime = MachineUnderstandingRuntime::new(
        identity(1),
        UnderstandingOrigin {
            installation_id: 4,
            schema_version: 1,
        },
    );
    let process = runtime
        .authorize_source(
            SourceId(1),
            1,
            1,
            &[DESC_PROCESS_CPU, DESC_PROCESS_MEMORY],
            true,
        )
        .unwrap();
    let host = runtime
        .authorize_source(SourceId(6), 1, 1, &[DESC_PRESSURE, DESC_APOLLO_CYCLE], true)
        .unwrap();
    let proxy = runtime
        .authorize_source(SourceId(8), 1, 1, &[DESC_NETWORK_BYTES_PER_SEC], false)
        .unwrap();
    let at = 100_000_000_000;
    assert!(runtime.begin_cycle(UnderstandingCycleInput {
        identity: identity(2),
        now_host_ns: at,
        workload: WorkloadClass::Compiling,
        cycle_p95_ms: Some(25.0),
        optional_work_allowed: true,
    }));
    for (permit, source, desc, quality, sequence) in [
        (
            &process,
            SourceId(1),
            DESC_PROCESS_CPU,
            ObservationQuality::Direct,
            1,
        ),
        (
            &process,
            SourceId(1),
            DESC_PROCESS_MEMORY,
            ObservationQuality::Direct,
            2,
        ),
        (
            &host,
            SourceId(6),
            DESC_PRESSURE,
            ObservationQuality::Direct,
            1,
        ),
        (
            &host,
            SourceId(6),
            DESC_APOLLO_CYCLE,
            ObservationQuality::Direct,
            2,
        ),
        (
            &proxy,
            SourceId(8),
            DESC_NETWORK_BYTES_PER_SEC,
            ObservationQuality::Proxy,
            1,
        ),
    ] {
        assert!(matches!(
            runtime.ingest(permit, make_fact(source, desc, quality, sequence, at), at),
            IngestDisposition::Inserted | IngestDisposition::Updated
        ));
    }
    runtime.record_own_cycle_us(130, at);
    runtime.record_own_resources(Some(1_234_000), Some(4.0), at);
    let view = runtime.publish_cycle(at);
    let readiness = &view.evolutionary_readiness;
    assert_eq!(readiness.observed_resource_scopes, 4);
    assert_eq!(
        readiness
            .resources
            .iter()
            .filter(|r| r.support == ResourceSupport::ProxyOnly)
            .count(),
        1
    );
    assert!(
        readiness
            .resources
            .iter()
            .find(|r| r.resource == ResourceScope::ProcessMemory)
            .unwrap()
            .prequential_forecast_eligible
    );
    assert_eq!(readiness.cost.sampled_world_ns, Some(at));
    assert_eq!(readiness.cost.own_cycle_us, Some(130));
    assert_eq!(readiness.verified_independent_task_attempts, 0);
    assert_eq!(readiness.verified_independent_machine_origins, 0);
    assert_eq!(readiness.causal_intervention_pairs, 0);
    assert!(!readiness.task_generalization_verified);
    assert!(!readiness.cross_machine_transfer_verified);
    assert!(!readiness.causal_benefit_verified && !readiness.promoted_to_core);
    assert_eq!(view.self_model.verified_benefit, None);
    assert!(!view.research_portfolio.field_generalization_verified);
    let reply = view.answer_at(UnderstandingQuery::KnowledgeGaps, at);
    assert_eq!(reply.evolutionary_readiness.observed_resource_scopes, 4);
    assert!(reply
        .evolutionary_readiness
        .hypotheses
        .iter()
        .any(|h| h.resource == ResourceScope::NetworkTraffic));
    assert_eq!(
        reply.evolutionary_readiness.cost.own_rss_bytes,
        Some(1_234_000)
    );

    // An administrative publication cannot extend the cost of the old world.
    let late = runtime.publish_owner_only(at + 2_000_000_000, at);
    assert_eq!(late.evolutionary_readiness.cost.own_cycle_us, None);
    assert_eq!(
        late.answer_at(UnderstandingQuery::KnowledgeGaps, at + 2_000_000_000)
            .evolutionary_readiness
            .cost
            .own_cycle_us,
        None
    );
    // Source8 remains explicitly Proxy even if other exact Direct expires.
    assert_eq!(
        late.answer_at(UnderstandingQuery::KnowledgeGaps, at + 2_000_000_000)
            .evolutionary_readiness
            .resources
            .iter()
            .find(|r| r.resource == ResourceScope::NetworkTraffic)
            .unwrap()
            .support,
        ResourceSupport::ProxyOnly
    );

    runtime.revoke_source(SourceId(1));
    let revoked = runtime.publish_owner_only(at + 2_100_000_000, at);
    let claims = &revoked
        .answer_at(UnderstandingQuery::KnowledgeGaps, at + 2_100_000_000)
        .evolutionary_readiness;
    assert_eq!(claims.observed_resource_scopes, 2);
    assert_eq!(
        claims
            .resources
            .iter()
            .find(|r| r.resource == ResourceScope::ProcessCpu)
            .unwrap()
            .support,
        ResourceSupport::Missing
    );
    assert_eq!(
        claims
            .resources
            .iter()
            .find(|r| r.resource == ResourceScope::ProcessMemory)
            .unwrap()
            .support,
        ResourceSupport::Missing
    );
    assert!(!claims.promoted_to_core);
    assert_eq!(revoked.self_model.verified_benefit, None);

    let expired = runtime.publish_owner_only(at + 11_000_000_000, at);
    let old = expired.answer_at(UnderstandingQuery::KnowledgeGaps, at + 11_000_000_000);
    assert_eq!(old.evolutionary_readiness.observed_resource_scopes, 0);
    assert!(old
        .evolutionary_readiness
        .resources
        .iter()
        .all(|r| r.support == ResourceSupport::Missing));
    assert!(old.evolutionary_readiness.cost.own_cycle_us.is_none());
    assert_eq!(
        old.evolutionary_readiness
            .verified_independent_task_attempts,
        0
    );
}

#[test]
fn r44_legacy_serialization_has_no_evidence_and_does_not_self_authorize() {
    let old = serde_json::json!({});
    let readiness: EvolutionaryReadiness = serde_json::from_value(old).unwrap_or_default();
    assert_eq!(readiness.observed_resource_scopes, 0);
    assert_eq!(readiness.verified_independent_task_attempts, 0);
    assert!(!readiness.promoted_to_core);
    assert_eq!(readiness.hypotheses.len(), 10);
    assert!(readiness
        .resources
        .iter()
        .all(|r| r.support == ResourceSupport::Missing));
}

#[test]
fn r43a_prior_completed_cycle_cost_retains_its_own_origin_after_new_world_tick() {
    let mut runtime = MachineUnderstandingRuntime::new(
        identity(1),
        UnderstandingOrigin {
            installation_id: 55,
            schema_version: 1,
        },
    );
    let at_1 = 100_000_000_000;
    assert!(runtime.begin_cycle(UnderstandingCycleInput {
        identity: identity(2),
        now_host_ns: at_1,
        workload: WorkloadClass::Compiling,
        cycle_p95_ms: Some(25.0),
        optional_work_allowed: true,
    }));
    runtime.record_own_resources(Some(5_000_000), Some(33.0), at_1);
    let before_completion = runtime.publish_cycle(at_1);
    assert_eq!(
        before_completion.evolutionary_readiness.cost.own_cycle_us, None,
        "a cycle being published has not yet measured its own completed cost"
    );
    runtime.record_own_cycle_us(500_000, at_1);
    let at_2 = at_1 + 200_000_000;
    assert!(runtime.begin_cycle(UnderstandingCycleInput {
        identity: identity(3),
        now_host_ns: at_2,
        workload: WorkloadClass::Compiling,
        cycle_p95_ms: Some(15.0),
        optional_work_allowed: true,
    }));
    runtime.record_own_resources(Some(2_000_000), Some(3.0), at_2);
    let next = runtime.publish_cycle(at_2);
    let cost = next.evolutionary_readiness.cost;
    assert_eq!(cost.sampled_world_ns, Some(at_2));
    assert_eq!(cost.own_cycle_us, Some(500_000));
    assert_eq!(
        cost.own_cycle_sampled_world_ns,
        Some(at_1),
        "T1's completed duration MUST NOT be relabeled as T2 duration"
    );
    assert_eq!(cost.own_resources_sampled_world_ns, Some(at_2));
    assert_eq!(cost.own_rss_bytes, Some(2_000_000));
    assert_eq!(next.self_model.own_cycle_us, Some(500_000));
    assert_eq!(next.self_model.own_rss_bytes, Some(2_000_000));
    let late = next.answer_at(UnderstandingQuery::ExplainSelf, at_2 + 900_000_000);
    assert_eq!(late.self_model.own_cycle_us, None);
    assert_eq!(late.self_model.own_rss_bytes, Some(2_000_000));
    assert_eq!(
        next.answer_at(UnderstandingQuery::ExplainSelf, at_2 + 900_000_000)
            .evolutionary_readiness
            .cost
            .own_cycle_us,
        None
    );
    assert_eq!(
        next.answer_at(UnderstandingQuery::ExplainSelf, at_2 + 900_000_000)
            .evolutionary_readiness
            .cost
            .own_rss_bytes,
        Some(2_000_000)
    );
    runtime.record_own_cycle_us(5_000, at_2);
    let owner_only = runtime.publish_owner_only(at_2 + 950_000_000, at_2);
    assert_eq!(
        owner_only
            .evolutionary_readiness
            .cost
            .own_cycle_sampled_world_ns,
        Some(at_2)
    );
    assert_eq!(
        owner_only
            .answer_at(UnderstandingQuery::ExplainSelf, at_2 + 950_000_000)
            .evolutionary_readiness
            .cost
            .own_cycle_us,
        Some(5_000),
        "owner-only may expose a completed already-measured T2 cycle but never mint T3 cost"
    );
    assert!(
        !owner_only
            .evolutionary_readiness
            .task_generalization_verified
    );
    let at_3 = at_2 + 2_000_000_000;
    assert!(runtime.begin_cycle(UnderstandingCycleInput {
        identity: identity(4),
        now_host_ns: at_3,
        workload: WorkloadClass::Compiling,
        cycle_p95_ms: Some(17.0),
        optional_work_allowed: true,
    }));
    runtime.record_own_resources(None, None, at_3);
    let raw = runtime.publish_cycle(at_3);
    assert_eq!(raw.self_model.own_cycle_us, None);
    assert_eq!(raw.self_model.own_rss_bytes, None);
    assert_eq!(raw.self_model.own_cpu_percent, None);
    let health = MachineUnderstandingHealth::from_snapshot(&raw);
    assert_eq!(health.own_cycle_us, None);
    assert_eq!(health.own_rss_bytes, None);
    assert_eq!(
        raw.evolutionary_readiness.cost.own_cycle_us, None,
        "even raw CURRENT snapshot cannot show expired T2 cost as T3 cost"
    );
    assert_eq!(
        raw.answer_at(UnderstandingQuery::ExplainSelf, at_3)
            .evolutionary_readiness
            .cost
            .own_cycle_us,
        None
    );
}

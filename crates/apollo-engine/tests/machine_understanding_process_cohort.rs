//! R87–R94 integrated synthetic-collector schedule -> authenticated runtime.
//! The *production adapter* uses already-refreshed sysinfo and kernel
//! PID+birth verification. These deterministic identities are TEST FIXTURES,
//! not a captured OS population, independent human task or causal A/B arm.
use std::collections::BTreeSet;

use apollo_engine::engine::machine_understanding::*;
use apollo_engine::engine::world_state::WorldIdentity;

const T0: u64 = 200_000_000_000;
const MIB: u64 = 1_048_576;
const INSTALLATION_EPOCH: u64 = 555;

#[test]
fn fresh_native_rss_remains_partial_after_census_ttl_without_inventing_population() {
    let mut runtime = MachineUnderstandingRuntime::new(
        identity(1),
        UnderstandingOrigin {
            installation_id: 81,
            schema_version: 1,
        },
    );
    let process = runtime
        .authorize_source(SourceId(1), 1, 1, &[DESC_PROCESS_MEMORY], true)
        .unwrap();
    let t = T0;
    assert!(runtime.begin_cycle(UnderstandingCycleInput {
        identity: identity(1),
        now_host_ns: t,
        workload: WorkloadClass::Compiling,
        cycle_p95_ms: None,
        optional_work_allowed: true,
    }));
    runtime.set_source_census(SourceId(1), 728, t);
    let first = runtime.publish_cycle(t);
    assert_eq!(
        first
            .source_census
            .get(&SourceId(1))
            .unwrap()
            .expected_entities,
        728
    );
    let at = t + 8_000_000_000;
    assert!(runtime.begin_cycle(UnderstandingCycleInput {
        identity: identity(2),
        now_host_ns: at,
        workload: WorkloadClass::Compiling,
        cycle_p95_ms: None,
        optional_work_allowed: true,
    }));
    let entity = process_instance_id_precise(INSTALLATION_EPOCH, 301, 4000, 55).unwrap();
    let rss = observed_fact(
        identity(2),
        SourceId(1),
        1,
        entity,
        EntityKind::ProcessInstance,
        DESC_PROCESS_MEMORY,
        FactValue::Count { value: 300 * MIB },
        at,
    );
    assert!(matches!(
        runtime.ingest(&process, rss, at),
        IngestDisposition::Inserted | IngestDisposition::Updated
    ));
    let sampled = runtime.publish_cycle(at);
    assert_eq!(
        sampled.coverage.get(&SourceId(1)),
        Some(&SourceStatus::Partial)
    );
    assert!(!sampled.source_census.contains_key(&SourceId(1)));
    assert!(sampled.entities.iter().any(|node| node.id == entity));
    let expired = runtime.publish_owner_only(at + 5_000_000_001, at);
    assert_eq!(
        expired.coverage.get(&SourceId(1)),
        Some(&SourceStatus::Stale)
    );
    assert!(!expired.source_census.contains_key(&SourceId(1)));
}

fn identity(revision: u64) -> UnderstandingIdentity {
    UnderstandingIdentity::new(WorldIdentity {
        daemon_epoch: INSTALLATION_EPOCH,
        revision,
        workload_id: 31,
        capability_revision: 5,
        process_revision: 2,
        session_revision: 3,
        thermal_revision: 1,
        ..WorldIdentity::default()
    })
}

#[allow(clippy::too_many_arguments)]
fn observed_fact(
    scope: UnderstandingIdentity,
    source: SourceId,
    sequence: u64,
    entity: EntityId,
    kind: EntityKind,
    descriptor: DescriptorId,
    value: FactValue,
    at_ns: u64,
) -> MachineFact {
    MachineFact {
        id: FactId((u64::from(source.0) << 56) | sequence),
        identity: scope,
        entity,
        entity_kind: kind,
        descriptor,
        source,
        source_generation: 1,
        sequence,
        observed_host_ns: at_ns,
        expires_host_ns: at_ns + 5_000_000_000,
        value: Some(value),
        quality: ObservationQuality::Direct,
        confidence: 1.0,
        evidence: None,
    }
}

#[test]
fn r108_real_permits_two_consecutive_preissued_joint_cohorts_without_regrant() {
    let mut runtime = MachineUnderstandingRuntime::new(
        identity(1),
        UnderstandingOrigin {
            installation_id: 81,
            schema_version: 1,
        },
    );
    let process = runtime
        .authorize_source(SourceId(1), 1, 1, &[DESC_PROCESS_MEMORY], true)
        .unwrap();
    let host = runtime
        .authorize_source(SourceId(6), 1, 1, &[DESC_PRESSURE], true)
        .unwrap();
    let entity = process_instance_id_precise(INSTALLATION_EPOCH, 301, 4000, 55).unwrap();
    for tick in 0..34_u64 {
        let at = T0 + tick * 2_400_000_000;
        let scope = identity(tick + 1);
        assert!(runtime.begin_cycle(UnderstandingCycleInput {
            identity: scope,
            now_host_ns: at,
            workload: WorkloadClass::Compiling,
            cycle_p95_ms: None,
            optional_work_allowed: true,
        }));
        assert!(matches!(
            runtime.ingest(
                &host,
                observed_fact(
                    scope,
                    SourceId(6),
                    tick + 1,
                    EntityId(1),
                    EntityKind::Host,
                    DESC_PRESSURE,
                    FactValue::Scalar {
                        value: 0.3 + tick as f64 * 0.001
                    },
                    at
                ),
                at
            ),
            IngestDisposition::Inserted | IngestDisposition::Updated
        ));
        assert!(matches!(
            runtime.ingest(
                &process,
                observed_fact(
                    scope,
                    SourceId(1),
                    tick + 1,
                    entity,
                    EntityKind::ProcessInstance,
                    DESC_PROCESS_MEMORY,
                    FactValue::Count {
                        value: (300 + tick) * MIB
                    },
                    at
                ),
                at
            ),
            IngestDisposition::Inserted | IngestDisposition::Updated
        ));
        assert!(runtime.observe_joint_resources(entity, at));
        assert!(!runtime.observe_joint_resources(entity, at)); // same receipts cannot score again
        let output = runtime.publish_cycle(at);
        let paired = &output.joint_resource_evidence;
        let within_cohort = tick % 17;
        assert_eq!(paired.pair_count, (within_cohort + 1) as u16);
        assert_eq!(paired.cohorts_started, tick / 17 + 1);
        assert_eq!(
            paired.historical_completed,
            tick / 17 + u64::from(within_cohort == 16)
        );
        if within_cohort < 16 {
            assert_eq!(paired.rss_model_mae_bytes, None);
            if within_cohort == 0 {
                assert_eq!(paired.training_resolved, 0);
                assert_eq!(paired.heldout_scored, 0);
            }
        } else {
            assert_eq!(paired.training_resolved, 8);
            assert_eq!(paired.heldout_scored, 8);
            assert!(paired.rss_model_mae_bytes.is_some());
            assert!(paired.pressure_persistence_mae_fraction.is_some());
        }
        assert!(!paired.independent_task_verified && !paired.causal_proof);
        assert!(!paired.net_benefit_verified && !paired.core_authority);
    }
    // Same numeric Source6 generation, NEW Arc, but SAME owner tick as the
    // second terminal holdout: the still-live RSS receipt must not be reused
    // to seed another cohort. A genuinely later pair may begin a new cohort.
    let completed_at = T0 + 33 * 2_400_000_000;
    let third_host = runtime
        .authorize_source(SourceId(6), 1, 1, &[DESC_PRESSURE], true)
        .unwrap();
    assert_eq!(
        runtime.ingest(
            &third_host,
            observed_fact(
                identity(34),
                SourceId(6),
                1,
                EntityId(1),
                EntityKind::Host,
                DESC_PRESSURE,
                FactValue::Scalar { value: 0.45 },
                completed_at
            ),
            completed_at
        ),
        IngestDisposition::Inserted
    );
    assert!(!runtime.observe_joint_resources(entity, completed_at));
    assert_eq!(
        runtime
            .snapshot()
            .joint_resource_evidence
            .historical_completed,
        2
    );
    let fresh_at = completed_at + 2_400_000_000;
    let scope = identity(35);
    assert!(runtime.begin_cycle(UnderstandingCycleInput {
        identity: scope,
        now_host_ns: fresh_at,
        workload: WorkloadClass::Compiling,
        cycle_p95_ms: None,
        optional_work_allowed: true,
    }));
    assert_eq!(
        runtime.ingest(
            &third_host,
            observed_fact(
                scope,
                SourceId(6),
                2,
                EntityId(1),
                EntityKind::Host,
                DESC_PRESSURE,
                FactValue::Scalar { value: 0.46 },
                fresh_at
            ),
            fresh_at
        ),
        IngestDisposition::Updated
    );
    assert!(matches!(
        runtime.ingest(
            &process,
            observed_fact(
                scope,
                SourceId(1),
                35,
                entity,
                EntityKind::ProcessInstance,
                DESC_PROCESS_MEMORY,
                FactValue::Count { value: 335 * MIB },
                fresh_at
            ),
            fresh_at
        ),
        IngestDisposition::Inserted | IngestDisposition::Updated
    ));
    assert!(runtime.observe_joint_resources(entity, fresh_at));
    let third = runtime.publish_cycle(fresh_at);
    assert_eq!(third.joint_resource_evidence.cohorts_started, 3);
    assert_eq!(third.joint_resource_evidence.historical_completed, 2);
    assert_eq!(third.joint_resource_evidence.pair_count, 1);
}

#[test]
fn r109_completed_runtime_optional_off_blocks_revival_until_new_source_arc() {
    let mut runtime = MachineUnderstandingRuntime::new(
        identity(1),
        UnderstandingOrigin {
            installation_id: 81,
            schema_version: 1,
        },
    );
    let process = runtime
        .authorize_source(SourceId(1), 1, 1, &[DESC_PROCESS_MEMORY], true)
        .unwrap();
    let old_host = runtime
        .authorize_source(SourceId(6), 1, 1, &[DESC_PRESSURE], true)
        .unwrap();
    let entity = process_instance_id_precise(INSTALLATION_EPOCH, 341, 4000, 55).unwrap();
    for tick in 0..17_u64 {
        let at = T0 + tick * 2_400_000_000;
        let scope = identity(tick + 1);
        assert!(runtime.begin_cycle(UnderstandingCycleInput {
            identity: scope,
            now_host_ns: at,
            workload: WorkloadClass::Compiling,
            cycle_p95_ms: None,
            optional_work_allowed: true,
        }));
        let pressure = observed_fact(
            scope,
            SourceId(6),
            tick + 1,
            EntityId(1),
            EntityKind::Host,
            DESC_PRESSURE,
            FactValue::Scalar {
                value: 0.2 + tick as f64 * 0.01,
            },
            at,
        );
        assert!(matches!(
            runtime.ingest(&old_host, pressure, at),
            IngestDisposition::Inserted | IngestDisposition::Updated
        ));
        let rss = observed_fact(
            scope,
            SourceId(1),
            tick + 1,
            entity,
            EntityKind::ProcessInstance,
            DESC_PROCESS_MEMORY,
            FactValue::Count {
                value: (200 + tick) * MIB,
            },
            at,
        );
        assert!(matches!(
            runtime.ingest(&process, rss, at),
            IngestDisposition::Inserted | IngestDisposition::Updated
        ));
        assert!(runtime.observe_joint_resources(entity, at));
    }
    let complete = runtime.publish_cycle(T0 + 16 * 2_400_000_000);
    assert_eq!(complete.joint_resource_evidence.historical_completed, 1);
    assert_eq!(complete.joint_resource_evidence.cohorts_started, 1);
    let off_at = T0 + 17 * 2_400_000_000;
    assert!(runtime.begin_cycle(UnderstandingCycleInput {
        identity: identity(18),
        now_host_ns: off_at,
        workload: WorkloadClass::Compiling,
        cycle_p95_ms: None,
        optional_work_allowed: false,
    }));
    let on_at = off_at + 2_400_000_000;
    let scope = identity(19);
    assert!(runtime.begin_cycle(UnderstandingCycleInput {
        identity: scope,
        now_host_ns: on_at,
        workload: WorkloadClass::Compiling,
        cycle_p95_ms: None,
        optional_work_allowed: true,
    }));
    assert!(matches!(
        runtime.ingest(
            &old_host,
            observed_fact(
                scope,
                SourceId(6),
                18,
                EntityId(1),
                EntityKind::Host,
                DESC_PRESSURE,
                FactValue::Scalar { value: 0.31 },
                on_at
            ),
            on_at
        ),
        IngestDisposition::Inserted | IngestDisposition::Updated
    ));
    assert!(matches!(
        runtime.ingest(
            &process,
            observed_fact(
                scope,
                SourceId(1),
                18,
                entity,
                EntityKind::ProcessInstance,
                DESC_PROCESS_MEMORY,
                FactValue::Count { value: 219 * MIB },
                on_at
            ),
            on_at
        ),
        IngestDisposition::Inserted | IngestDisposition::Updated
    ));
    assert!(!runtime.observe_joint_resources(entity, on_at));
    assert_eq!(
        runtime
            .publish_cycle(on_at)
            .joint_resource_evidence
            .cohorts_started,
        1
    );
    // Reauthorize Source6 with SAME numeric generation; the old Arc must be
    // unusable and the new one starts a cold technical cohort.
    let fresh_host = runtime
        .authorize_source(SourceId(6), 1, 1, &[DESC_PRESSURE], true)
        .unwrap();
    let next = on_at + 2_400_000_000;
    let scope = identity(20);
    assert!(runtime.begin_cycle(UnderstandingCycleInput {
        identity: scope,
        now_host_ns: next,
        workload: WorkloadClass::Compiling,
        cycle_p95_ms: None,
        optional_work_allowed: true,
    }));
    let old_receipt = observed_fact(
        scope,
        SourceId(6),
        19,
        EntityId(1),
        EntityKind::Host,
        DESC_PRESSURE,
        FactValue::Scalar { value: 0.32 },
        next,
    );
    assert_eq!(
        runtime.ingest(&old_host, old_receipt, next),
        IngestDisposition::PermissionRejected
    );
    let new_receipt = observed_fact(
        scope,
        SourceId(6),
        1,
        EntityId(1),
        EntityKind::Host,
        DESC_PRESSURE,
        FactValue::Scalar { value: 0.32 },
        next,
    );
    assert_eq!(
        runtime.ingest(&fresh_host, new_receipt, next),
        IngestDisposition::Inserted
    );
    assert!(matches!(
        runtime.ingest(
            &process,
            observed_fact(
                scope,
                SourceId(1),
                19,
                entity,
                EntityKind::ProcessInstance,
                DESC_PROCESS_MEMORY,
                FactValue::Count { value: 220 * MIB },
                next
            ),
            next
        ),
        IngestDisposition::Inserted | IngestDisposition::Updated
    ));
    assert!(runtime.observe_joint_resources(entity, next));
    let restarted = runtime.publish_cycle(next);
    assert_eq!(restarted.joint_resource_evidence.cohorts_started, 2);
    assert_eq!(restarted.joint_resource_evidence.historical_completed, 1);
    assert_eq!(restarted.joint_resource_evidence.pair_count, 1);
    assert_eq!(restarted.joint_resource_evidence.heldout_scored, 0);
    assert_eq!(restarted.joint_resource_evidence.rss_model_mae_bytes, None);
    assert!(!restarted.joint_resource_evidence.core_authority);
}

#[test]
fn r96_joint_rejects_missing_stale_and_proxy_pressure_no_zero_imputation() {
    let mut runtime = MachineUnderstandingRuntime::new(
        identity(1),
        UnderstandingOrigin {
            installation_id: 81,
            schema_version: 1,
        },
    );
    let process = runtime
        .authorize_source(SourceId(1), 1, 1, &[DESC_PROCESS_MEMORY], true)
        .unwrap();
    let host = runtime
        .authorize_source(SourceId(6), 1, 1, &[DESC_PRESSURE], true)
        .unwrap();
    let entity = process_instance_id_precise(INSTALLATION_EPOCH, 311, 4000, 55).unwrap();
    assert!(runtime.begin_cycle(UnderstandingCycleInput {
        identity: identity(1),
        now_host_ns: T0,
        workload: WorkloadClass::Compiling,
        cycle_p95_ms: None,
        optional_work_allowed: true,
    }));
    assert_eq!(
        runtime.ingest(
            &process,
            observed_fact(
                identity(1),
                SourceId(1),
                1,
                entity,
                EntityKind::ProcessInstance,
                DESC_PROCESS_MEMORY,
                FactValue::Count { value: 200 * MIB },
                T0
            ),
            T0
        ),
        IngestDisposition::Inserted
    );
    assert!(!runtime.observe_joint_resources(entity, T0));
    let mut proxy = observed_fact(
        identity(1),
        SourceId(6),
        1,
        EntityId(1),
        EntityKind::Host,
        DESC_PRESSURE,
        FactValue::Scalar { value: 0.3 },
        T0,
    );
    proxy.quality = ObservationQuality::Proxy;
    assert_eq!(
        runtime.ingest(&host, proxy, T0),
        IngestDisposition::Inserted
    );
    assert!(!runtime.observe_joint_resources(entity, T0));
    assert_eq!(
        runtime.publish_cycle(T0).joint_resource_evidence.pair_count,
        0
    );
    runtime.revoke_source(SourceId(6));
    assert!(!runtime.observe_joint_resources(entity, T0));
}

#[test]
fn r91_r92_128_pid_bounded_sampler_drives_preissued_rss_and_independent_source6() {
    let mut runtime = MachineUnderstandingRuntime::new(
        identity(1),
        UnderstandingOrigin {
            installation_id: 81,
            schema_version: 1,
        },
    );
    let processes = runtime
        .authorize_source(SourceId(1), 1, 1, &[DESC_PROCESS_MEMORY], true)
        .unwrap();
    let host = runtime
        .authorize_source(SourceId(6), 1, 1, &[DESC_PRESSURE], true)
        .unwrap();
    let pids: Vec<u32> = (101..229).collect();
    let mut sampler = BoundedProcessSampler::default();
    let scope = ProcessSamplingScope {
        source_generation: 1,
        workload_id: 31,
        context_revision: 1,
        workload: WorkloadClass::Compiling,
    };
    let mut offset = 0;
    let mut process_sequence = 0;
    let mut fair_census = BTreeSet::new();
    let mut anchor = None;
    let mut preissued_rss = 0;
    let mut resolved_rss = 0;
    // The existing Source6 Direct pressure publisher can sample on every
    // 1.2s world tick, while the actual collector refreshes process table
    // only every *second* tick (2.4s), including display-limited 2-slot
    // refreshes. No unscheduled Source1 labels are inserted.
    for cycle in 0..128_u64 {
        let at_ns = T0 + cycle * 1_200_000_000;
        let current = identity(cycle + 1);
        assert!(runtime.begin_cycle(UnderstandingCycleInput {
            identity: current,
            now_host_ns: at_ns,
            workload: WorkloadClass::Compiling,
            cycle_p95_ms: Some(35.0),
            optional_work_allowed: true,
        }));
        let pressure = observed_fact(
            current,
            SourceId(6),
            cycle + 1,
            EntityId(1),
            EntityKind::Host,
            DESC_PRESSURE,
            FactValue::Scalar {
                value: 0.25 + f64::from((cycle % 6) as u32) * 0.01,
            },
            at_ns,
        );
        assert!(matches!(
            runtime.ingest(&host, pressure, at_ns),
            IngestDisposition::Inserted | IngestDisposition::Updated
        ));
        if cycle % 2 == 0 {
            let budget = if cycle % 10 == 0 { 2 } else { 8 };
            let (indices, next) =
                sampler.choose(pids.len(), offset, budget, at_ns, scope, |index| {
                    pids[index]
                });
            offset = next;
            assert_eq!(indices.len(), budget);
            assert_eq!(
                indices.iter().copied().collect::<BTreeSet<_>>().len(),
                budget
            );
            for (place, index) in indices.into_iter().enumerate() {
                let pid = pids[index];
                let entity = process_instance_id_precise(
                    INSTALLATION_EPOCH,
                    pid,
                    u64::from(pid) + 4_000,
                    300,
                )
                .unwrap();
                sampler.verified_identity(pid, entity, at_ns);
                if anchor.is_none() {
                    anchor = Some((pid, entity));
                }
                if place > 0 {
                    fair_census.insert(pid);
                }
                process_sequence += 1;
                let fact = observed_fact(
                    current,
                    SourceId(1),
                    process_sequence,
                    entity,
                    EntityKind::ProcessInstance,
                    DESC_PROCESS_MEMORY,
                    FactValue::Count {
                        value: (256 + cycle + (u64::from(pid) % 5)) * MIB,
                    },
                    at_ns,
                );
                assert!(matches!(
                    runtime.ingest(&processes, fact, at_ns),
                    IngestDisposition::Inserted | IngestDisposition::Updated
                ));
            }
            runtime.set_source_census(SourceId(1), pids.len() as u32, at_ns);
        }
        let view = runtime.publish_cycle(at_ns);
        if let Some((_, anchored_entity)) = anchor {
            if view.forecasts.iter().any(|f| {
                f.entity == anchored_entity
                    && f.descriptor == DESC_PROCESS_MEMORY
                    && f.source == SourceId(1)
                    && f.unit == Unit::Bytes
                    && f.issued_ns == at_ns
            }) {
                preissued_rss += 1;
            }
            if let Some(score) = view.forecast_scores.iter().find(|score| {
                score.entity == anchored_entity && score.descriptor == DESC_PROCESS_MEMORY
            }) {
                resolved_rss = score.resolved;
            }
        }
    }
    let (_, anchored_entity) = anchor.unwrap();
    let snapshot = runtime.snapshot();
    assert!(
        preissued_rss >= 30,
        "preissued, original-clock RSS predictions persisted"
    );
    assert!(
        resolved_rss >= 20,
        "future exact ProcessInstance RSS outcomes resolved"
    );
    assert!(
        fair_census.len() >= 60,
        "the fixed anchor never starves fair process census"
    );
    assert!(
        snapshot.forecast_scores.iter().any(|score| {
            score.entity == EntityId(1) && score.descriptor == DESC_PRESSURE && score.resolved >= 50
        }),
        "Source6 pressure stays independently scoreable"
    );
    let answer = runtime.answer(UnderstandingQuery::Predict {
        descriptor: DESC_PROCESS_MEMORY,
    });
    assert!(
        answer.claims.iter().any(|claim| {
            claim.entity == Some(anchored_entity)
                && claim.source == Some(SourceId(1))
                && claim.unit == Some(Unit::Bytes)
                && claim.workload_id == Some(31)
                && claim.quality == ObservationQuality::Derived
                && claim.knowledge == KnowledgeClass::Predicted
                && matches!(claim.value, Some(FactValue::Count { .. }))
        }),
        "the local runtime Predict path must match typed immutable snapshot output"
    );
    assert!(
        snapshot
            .forecast_scores
            .iter()
            .filter(|score| score.descriptor == DESC_PROCESS_MEMORY)
            .all(|score| !score.promoted),
        "RSS Bytes may be scored observationally, never Core-promoted"
    );
    assert_eq!(snapshot.self_model.verified_benefit, None);
}

#[test]
fn r120_real_permits_feed_bounded_source6_forecast_after_rss_saturation_without_evicting_issued() {
    let mut runtime = MachineUnderstandingRuntime::new(
        identity(1),
        UnderstandingOrigin {
            installation_id: 81,
            schema_version: 1,
        },
    );
    let processes = runtime
        .authorize_source(SourceId(1), 1, 1, &[DESC_PROCESS_MEMORY], true)
        .expect("real Source1 registration");
    let host = runtime
        .authorize_source(
            SourceId(6),
            1,
            1,
            &[DESC_PRESSURE, DESC_HOST_CPU_BUSY],
            true,
        )
        .expect("real Source6 registration");
    let mut source1_sequence = 0;
    // Sixteen distinct birth-scoped process facts are admitted into the
    // physical-observation graph, but only fourteen predictor slots are
    // allowed to hold preissued Source1 windows.
    for step in 0..2_u64 {
        let at = T0 + step * 1_000_000_000;
        let current = identity(step + 1);
        assert!(runtime.begin_cycle(UnderstandingCycleInput {
            identity: current,
            now_host_ns: at,
            workload: WorkloadClass::Compiling,
            cycle_p95_ms: None,
            optional_work_allowed: true,
        }));
        for index in 1..=14_u32 {
            source1_sequence += 1;
            let entity = process_instance_id_precise(
                INSTALLATION_EPOCH,
                300 + index,
                4000 + u64::from(index),
                15,
            )
            .unwrap();
            let fact = observed_fact(
                current,
                SourceId(1),
                source1_sequence,
                entity,
                EntityKind::ProcessInstance,
                DESC_PROCESS_MEMORY,
                FactValue::Count {
                    value: (400 + u64::from(index) + step) * MIB,
                },
                at,
            );
            assert!(matches!(
                runtime.ingest(&processes, fact, at),
                IngestDisposition::Inserted | IngestDisposition::Updated
            ));
        }
    }
    // Later fair Source1 census entries are observed AFTER the first 14
    // physical outcome reservations were issued. They cannot evict those
    // pending windows, even though their own descriptive Direct facts enter.
    let later = T0 + 1_100_000_000;
    let later_identity = identity(3);
    assert!(runtime.begin_cycle(UnderstandingCycleInput {
        identity: later_identity,
        now_host_ns: later,
        workload: WorkloadClass::Compiling,
        cycle_p95_ms: None,
        optional_work_allowed: true,
    }));
    for index in 15..=16_u32 {
        source1_sequence += 1;
        let entity = process_instance_id_precise(
            INSTALLATION_EPOCH,
            300 + index,
            4000 + u64::from(index),
            15,
        )
        .unwrap();
        let fact = observed_fact(
            later_identity,
            SourceId(1),
            source1_sequence,
            entity,
            EntityKind::ProcessInstance,
            DESC_PROCESS_MEMORY,
            FactValue::Count {
                value: (400 + u64::from(index)) * MIB,
            },
            later,
        );
        assert!(matches!(
            runtime.ingest(&processes, fact, later),
            IngestDisposition::Inserted | IngestDisposition::Updated
        ));
    }
    let before = runtime.publish_cycle(later);
    let originals = before
        .forecasts
        .iter()
        .filter(|forecast| {
            forecast.source == SourceId(1) && forecast.descriptor == DESC_PROCESS_MEMORY
        })
        .map(|forecast| forecast.id)
        .collect::<BTreeSet<_>>();
    assert_eq!(originals.len(), 14);
    assert_eq!(before.self_model.predictor_evictions, 0);

    let metrics = [DESC_PRESSURE, DESC_HOST_CPU_BUSY];
    for step in 0..=2_u64 {
        let at = T0 + 2_000_000_000 + step * 500_000_000;
        let current = identity(4 + step);
        assert!(runtime.begin_cycle(UnderstandingCycleInput {
            identity: current,
            now_host_ns: at,
            workload: WorkloadClass::Compiling,
            cycle_p95_ms: None,
            optional_work_allowed: true,
        }));
        for (i, descriptor) in metrics.into_iter().enumerate() {
            let fact = observed_fact(
                current,
                SourceId(6),
                step * 2 + i as u64 + 1,
                EntityId(1),
                EntityKind::Host,
                descriptor,
                FactValue::Scalar {
                    value: 0.30 + step as f64 * 0.01,
                },
                at,
            );
            assert!(matches!(
                runtime.ingest(&host, fact, at),
                IngestDisposition::Inserted | IngestDisposition::Updated
            ));
        }
        let view = runtime.publish_cycle(at);
        if step == 1 {
            assert!(view.forecasts.iter().any(|forecast| {
                forecast.source == SourceId(6)
                    && forecast.descriptor == DESC_PRESSURE
                    && forecast.issued_ns == at
                    && forecast.target_at_ns == at + 500_000_000
            }));
            assert!(view.forecasts.iter().any(|forecast| {
                forecast.source == SourceId(6)
                    && forecast.descriptor == DESC_HOST_CPU_BUSY
                    && forecast.issued_ns == at
                    && forecast.target_at_ns == at + 500_000_000
            }));
        }
        if step == 2 {
            assert!(metrics
                .iter()
                .all(|metric| view.forecast_scores.iter().any(|score| {
                    score.entity == EntityId(1)
                        && score.descriptor == *metric
                        && score.resolved >= 1
                })));
            assert_eq!(view.self_model.predictor_evictions, 0);
            assert_eq!(
                view.coverage.get(&SourceId(6)),
                Some(&SourceStatus::Verified)
            );
            assert!(!view.joint_resource_evidence.core_authority);
        }
    }
    let completed = runtime.snapshot();
    assert!(
        originals
            .iter()
            .all(|id| completed.forecasts.iter().any(|f| f.id == *id)),
        "none of the independent Source1 preissued windows can be evicted for host admission"
    );
    assert_eq!(completed.self_model.verified_benefit, None);
}

#[test]
fn r93_no_census_label_cannot_be_replaced_with_zero_or_future_outcome() {
    let pids = [20, 30, 40];
    let mut sampler = BoundedProcessSampler::default();
    let scope = ProcessSamplingScope {
        source_generation: 1,
        workload_id: 17,
        context_revision: 1,
        workload: WorkloadClass::Compiling,
    };
    let (selected, cursor) = sampler.choose(3, 0, 2, T0, scope, |i| pids[i]);
    sampler.verified_identity(pids[selected[0]], EntityId(100), T0);
    assert!(sampler.anchored());
    // A >TTL gap cannot be extended to chase a later successful RSS outcome.
    let (next, _) = sampler.choose(3, cursor, 2, T0 + 6_000_000_000, scope, |i| pids[i]);
    assert_ne!(pids[next[0]], 20);
    assert!(!sampler.anchored());
    let (_, _) = sampler.choose(
        3,
        cursor,
        2,
        T0 + 6_100_000_000,
        ProcessSamplingScope {
            workload: WorkloadClass::Browsing,
            ..scope
        },
        |i| pids[i],
    );
    assert!(!sampler.anchored());
    sampler.reset_scope();
    assert!(!sampler.anchored());
}

#[test]
#[ignore = "manual deterministic bounded selection microbenchmark, no host probe or causal A/B"]
fn r94_sampler_cost_1024_pids_budget_two_and_eight() {
    use std::time::Instant;
    let pids: Vec<u32> = (100..1_124).collect();
    let scope = ProcessSamplingScope {
        source_generation: 1,
        workload_id: 31,
        context_revision: 2,
        workload: WorkloadClass::Compiling,
    };
    const N: usize = 2_000;
    for budget in [2_usize, 8] {
        let mut sampler = BoundedProcessSampler::default();
        let mut cursor = 0;
        let mut durations_us = Vec::with_capacity(N);
        for step in 0..(N + 64) {
            let at = T0 + step as u64 * 2_400_000_000;
            let clock = Instant::now();
            let (indices, next) =
                sampler.choose(pids.len(), cursor, budget, at, scope, |i| pids[i]);
            if let Some(&index) = indices.first() {
                // No sysinfo/OS call. This emulates a valid technical
                // identity receipt, not a real human or machine origin.
                sampler.verified_identity(pids[index], EntityId(u64::from(pids[index])), at);
            }
            let elapsed = clock.elapsed().as_secs_f64() * 1_000_000.0;
            cursor = next;
            assert_eq!(indices.len(), budget);
            if step >= 64 {
                durations_us.push(elapsed);
            }
        }
        durations_us.sort_by(f64::total_cmp);
        let stats = sampler.stats();
        assert_eq!(stats.refreshed_censuses, (N + 64) as u64);
        assert!(stats.fair_process_slots >= N as u64);
        println!(
            "EMI_PROCESS_SAMPLER_BENCH count=1024 budget={} n={} p50_us={:.3} p95_us={:.3} max_us={:.3} anchored={} scheduled={} verified={} missed={} fair_slots={} (absolute synthetic sample-only cost, not system A/B or causal benefit)",
            budget, N, durations_us[N / 2], durations_us[N * 95 / 100],
            durations_us[N - 1], stats.anchor_windows_started,
            stats.anchor_scheduled, stats.anchor_verified,
            stats.anchor_missed, stats.fair_process_slots
        );
    }
}

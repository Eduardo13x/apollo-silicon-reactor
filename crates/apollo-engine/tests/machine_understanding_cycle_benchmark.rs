//! Optional local synthetic performance diagnostic; never touches production.
//! Run with: cargo test -p apollo-engine --test machine_understanding_cycle_benchmark --locked -- --ignored --nocapture
use apollo_engine::engine::machine_understanding::*;
use apollo_engine::engine::world_state::WorldIdentity;
use std::time::Instant;

fn identity(revision: u64) -> UnderstandingIdentity {
    UnderstandingIdentity::new(WorldIdentity {
        daemon_epoch: 7,
        revision,
        workload_id: 1,
        capability_revision: 1,
        session_revision: 1,
        ..WorldIdentity::default()
    })
}

fn prepared(count: usize) -> MachineUnderstandingRuntime {
    let mut runtime = MachineUnderstandingRuntime::new(
        identity(1),
        UnderstandingOrigin {
            installation_id: 42,
            schema_version: 1,
        },
    );
    let permits = (0..4)
        .map(|i| {
            runtime
                .authorize_source(SourceId(6 + i), 1, 1, &[DESC_PRESSURE], true)
                .unwrap()
        })
        .collect::<Vec<_>>();
    assert!(runtime.begin_cycle(UnderstandingCycleInput {
        identity: identity(2),
        now_host_ns: 1_000_000_000,
        workload: WorkloadClass::Idle,
        cycle_p95_ms: Some(35.0),
        optional_work_allowed: false,
    }));
    for i in 0..count {
        let src = i / 2048;
        assert!(matches!(
            runtime.ingest(
                &permits[src],
                MachineFact {
                    id: FactId((i + 1) as u64),
                    identity: identity(2),
                    entity: EntityId((i % 2048 + 1) as u64),
                    entity_kind: EntityKind::Host,
                    descriptor: DESC_PRESSURE,
                    source: SourceId(6 + src as u16),
                    source_generation: 1,
                    sequence: (i % 2048 + 1) as u64,
                    observed_host_ns: 1_000_000_000,
                    expires_host_ns: 4_000_000_000,
                    value: Some(FactValue::Scalar { value: 0.35 }),
                    quality: ObservationQuality::Direct,
                    confidence: 1.0,
                    evidence: None,
                },
                1_000_000_000
            ),
            IngestDisposition::Inserted | IngestDisposition::Updated
        ));
    }
    assert_eq!(
        runtime.publish_cycle(1_000_000_000).query_claims.len(),
        count
    );
    runtime
}

fn own_usage() -> (u64, u64) {
    let mut ptr = std::mem::MaybeUninit::<libc::rusage>::uninit();
    if unsafe { libc::getrusage(libc::RUSAGE_SELF, ptr.as_mut_ptr()) } != 0 {
        return (0, 0);
    }
    let usage = unsafe { ptr.assume_init() };
    let sec = (usage.ru_utime.tv_sec as u64).saturating_add(usage.ru_stime.tv_sec as u64);
    let usec = (usage.ru_utime.tv_usec as u64).saturating_add(usage.ru_stime.tv_usec as u64);
    (
        sec.saturating_mul(1_000_000).saturating_add(usec),
        usage.ru_maxrss as u64,
    )
}

fn measure(label: &str, count: usize, owner_only: bool) {
    let mut runtime = prepared(count);
    const SAMPLES: usize = 36;
    const WARM: usize = 6;
    let resource_before = own_usage();
    let mut timings = Vec::new();
    for i in 0..(SAMPLES + WARM) {
        let now = 2_000_000_000 + i as u64 * 1_000_000;
        let started = Instant::now();
        if owner_only {
            let _ = runtime.publish_owner_only(now, 1_000_000_000);
        } else {
            assert!(runtime.begin_cycle(UnderstandingCycleInput {
                identity: identity(3 + i as u64),
                now_host_ns: now,
                workload: WorkloadClass::Idle,
                cycle_p95_ms: Some(35.0),
                optional_work_allowed: false,
            }));
            let _ = runtime.publish_cycle(now);
        }
        if i >= WARM {
            timings.push(started.elapsed().as_secs_f64() * 1_000_000.0);
        }
    }
    timings.sort_by(f64::total_cmp);
    let resource_after = own_usage();
    println!(
        "EMI_BENCH occupancy={} mode={} n={} p50_us={:.1} p95_us={:.1} max_us={:.1} cpu_delta_us={} process_maxrss_before={} process_maxrss_after={} (not an A/B or causal claim)",
        count, label, SAMPLES, timings[SAMPLES/2], timings[SAMPLES*95/100],
        timings[SAMPLES-1], resource_after.0.saturating_sub(resource_before.0),
        resource_before.1, resource_after.1
    );
}

fn measure_expiry_boundary(count: usize) {
    let mut runtime = prepared(count);
    // The earlier benchmark measures steady no-expiry. This is the actual
    // owner-only T+delta path across the descriptor TTL boundary, followed
    // by a second publication with nothing left to retire.
    let before = own_usage();
    let started = Instant::now();
    let first = runtime.publish_owner_only(4_000_000_001, 1_000_000_000);
    let expiry_us = started.elapsed().as_secs_f64() * 1_000_000.0;
    assert!(first.query_claims.is_empty());
    let again = Instant::now();
    let second = runtime.publish_owner_only(4_000_000_002, 1_000_000_000);
    let after_expiry_us = again.elapsed().as_secs_f64() * 1_000_000.0;
    assert!(second.query_claims.is_empty());
    let after = own_usage();
    println!(
        "EMI_BENCH owner-expiry occupancy={} first_us={:.1} subsequent_us={:.1} cpu_delta_us={} maxrss_before={} maxrss_after={} (single-path synthetic, not A/B)",
        count, expiry_us, after_expiry_us,
        after.0.saturating_sub(before.0), before.1, after.1,
    );
}

#[test]
#[ignore = "manual controlled synthetic benchmark, not a CI threshold"]
fn cycle_publishing_cost_0_2048_8192_facts() {
    for count in [0, 2048, 8192] {
        measure("begin+publish", count, false);
        measure("owner-only", count, true);
        measure_expiry_boundary(count);
    }
}

#[test]
#[ignore = "manual bounded Source1 RSS + Source6 pressure synthetic benchmark, no causal inference"]
fn r61_mixed_process_rss_bytes_and_host_pressure_prequential_cost() {
    // Same 8 stable process-instance entities throughout the phase, separate
    // Source1 and Source6 sequences, actual begin+ingest+publish every tick.
    // No live host PID scan, task evidence, A/B before/after or new actuator.
    const WARM: usize = 8;
    const N: usize = 36;
    let mut runtime = MachineUnderstandingRuntime::new(
        identity(1),
        UnderstandingOrigin {
            installation_id: 44,
            schema_version: 1,
        },
    );
    let process_permit = runtime
        .authorize_source(SourceId(1), 1, 1, &[DESC_PROCESS_MEMORY], true)
        .unwrap();
    let host_permit = runtime
        .authorize_source(SourceId(6), 1, 1, &[DESC_PRESSURE], true)
        .unwrap();
    let before = own_usage();
    let mut timings = Vec::with_capacity(N);
    for index in 1..=(WARM + N) {
        let step = index as u64;
        let now_ns = 5_000_000_000 + step * 1_000_000_000;
        let current = identity(step + 1);
        let started = Instant::now();
        assert!(runtime.begin_cycle(UnderstandingCycleInput {
            identity: current,
            now_host_ns: now_ns,
            workload: WorkloadClass::Compiling,
            cycle_p95_ms: Some(30.0),
            optional_work_allowed: true,
        }));
        for pid in 1..=8_u64 {
            let id = (step - 1) * 8 + pid;
            let entity = process_instance_id(7, 200 + pid as u32, 18).unwrap();
            assert!(matches!(
                runtime.ingest(
                    &process_permit,
                    MachineFact {
                        id: FactId(id),
                        identity: current,
                        entity,
                        entity_kind: EntityKind::ProcessInstance,
                        descriptor: DESC_PROCESS_MEMORY,
                        source: SourceId(1),
                        source_generation: 1,
                        sequence: id,
                        observed_host_ns: now_ns,
                        expires_host_ns: now_ns + 5_000_000_000,
                        value: Some(FactValue::Count {
                            value: (128 + pid + step % 5) * 1024 * 1024
                        }),
                        quality: ObservationQuality::Direct,
                        confidence: 1.0,
                        evidence: None,
                    },
                    now_ns
                ),
                IngestDisposition::Inserted | IngestDisposition::Updated
            ));
        }
        assert!(matches!(
            runtime.ingest(
                &host_permit,
                MachineFact {
                    id: FactId(step),
                    identity: current,
                    entity: EntityId(1),
                    entity_kind: EntityKind::Host,
                    descriptor: DESC_PRESSURE,
                    source: SourceId(6),
                    source_generation: 1,
                    sequence: step,
                    observed_host_ns: now_ns,
                    expires_host_ns: now_ns + 5_000_000_000,
                    value: Some(FactValue::Scalar {
                        value: 0.28 + (step % 5) as f64 * 0.01
                    }),
                    quality: ObservationQuality::Direct,
                    confidence: 1.0,
                    evidence: None,
                },
                now_ns
            ),
            IngestDisposition::Inserted | IngestDisposition::Updated
        ));
        let view = runtime.publish_cycle(now_ns);
        assert!(view.evolutionary_readiness.resources.iter().any(|e| {
            e.resource == ResourceScope::ProcessMemory
                && e.support == ResourceSupport::Direct
                && e.prequential_forecast_eligible
        }));
        if index > WARM {
            timings.push(started.elapsed().as_secs_f64() * 1_000_000.0);
        }
    }
    timings.sort_by(f64::total_cmp);
    let after = own_usage();
    assert_eq!(timings.len(), N);
    let final_snapshot = runtime.snapshot();
    let scores = &final_snapshot.forecast_scores;
    assert!(scores
        .iter()
        .any(|s| s.descriptor == DESC_PROCESS_MEMORY && s.resolved > 0));
    assert!(scores
        .iter()
        .any(|s| s.descriptor == DESC_PRESSURE && s.resolved > 0));
    assert_eq!(
        runtime
            .snapshot()
            .evolutionary_readiness
            .verified_independent_task_attempts,
        0
    );
    println!(
        "EMI_MEMORY_BENCH mixed-rss8-pressure1 n={} p50_us={:.1} p95_us={:.1} max_us={:.1} cpu_delta_us={} process_maxrss_before={} process_maxrss_after={} (single deterministic technical fixture, NOT paired A/B or causal benefit)",
        N, timings[N / 2], timings[N * 95 / 100], timings[N - 1],
        after.0.saturating_sub(before.0), before.1, after.1,
    );
}

#[test]
#[ignore = "synthetic technical worker receipt lifecycle; no actual host scan or A/B claim"]
fn r72_technical_worker_start_terminal_prequential_bounded_cost() {
    const WARM: usize = 8;
    const N: usize = 36;
    let before = own_usage();
    let mut timings = Vec::with_capacity(N);
    for sample in 0..WARM + N {
        let mut runtime = MachineUnderstandingRuntime::new(
            identity(1),
            UnderstandingOrigin {
                installation_id: 44,
                schema_version: 1,
            },
        );
        let permit = runtime
            .authorize_source(SourceId(5), 1, 1, &[DESC_LAUNCHD_RUNNING], true)
            .unwrap();
        let started = Instant::now();
        for step in 1..=16_u64 {
            let now = 12_000_000_000 + step * 1_000_000_000;
            let current = identity(step + 1);
            assert!(runtime.begin_cycle(UnderstandingCycleInput {
                identity: current,
                now_host_ns: now,
                workload: WorkloadClass::Compiling,
                cycle_p95_ms: Some(25.0),
                optional_work_allowed: true,
            }));
            assert!(runtime.begin_technical_scan(&permit, current, step, now - 75_000_000, now,));
            assert!(runtime.finish_technical_scan(
                &permit,
                current,
                step,
                now + 50_000_000,
                now + 60_000_000,
                false,
            ));
            runtime.publish_cycle(now + 60_000_000);
        }
        assert_eq!(
            runtime
                .snapshot()
                .technical_task_evidence
                .heldout_prequential_scored,
            8
        );
        assert!(!runtime.snapshot().technical_task_evidence.core_authority);
        if sample >= WARM {
            timings.push(started.elapsed().as_secs_f64() * 1_000_000.0);
        }
    }
    timings.sort_by(f64::total_cmp);
    let after = own_usage();
    println!(
        "EMI_TECH_TASK_BENCH synthetic-16-actual-worker-shaped-receipts n={} p50_us={:.1} p95_us={:.1} max_us={:.1} cpu_delta_us={} process_maxrss_before={} process_maxrss_after={} (no launchctl, host probe, A/B or causal claim)",
        N, timings[N / 2], timings[N * 95 / 100], timings[N - 1],
        after.0.saturating_sub(before.0), before.1, after.1
    );
}

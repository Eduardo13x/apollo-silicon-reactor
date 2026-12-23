//! Independent in-process A/B/C microbenchmark. Run with --nocapture.
//! No Apollo daemon, sockets, permissions, restart, system writes or actuation.
//! A: baseline loop. B: typed observations/queries. C: B + Unified Core
//! with empty nomination set (real NoAction, never a fake causal receipt).

use std::hint::black_box;
use std::time::Instant;

use apollo_engine::engine::capability_graph::CapabilityGraph;
use apollo_engine::engine::cognitive_runtime::{
    CognitiveRequest, CognitiveRollout, CognitiveRuntime,
};
use apollo_engine::engine::machine_understanding::{
    DescriptorId, EntityId, EntityKind, FactId, FactValue, MachineFact,
    MachineUnderstandingRuntime, ObservationQuality, SourceId, UnderstandingCycleInput,
    UnderstandingIdentity, UnderstandingOrigin, UnderstandingQuery, WorkloadClass, DESC_PRESSURE,
};
use apollo_engine::engine::rsi::GenerationId;
use apollo_engine::engine::unified_cognitive_state::{UnifiedState, UnifiedStateInputs};
use apollo_engine::engine::world_state::{FeatureStore, WorldIdentity, WorldStateSnapshot};

const N: u64 = 2_000;

fn identity(revision: u64) -> UnderstandingIdentity {
    UnderstandingIdentity::new(WorldIdentity {
        daemon_epoch: 1892,
        revision,
        capability_revision: 7,
        session_revision: 1,
        thermal_revision: 1,
        process_revision: 1,
        ..WorldIdentity::default()
    })
}

fn sample(sequence: u64, time_ns: u64) -> MachineFact {
    MachineFact {
        id: FactId(sequence),
        identity: identity(sequence + 1),
        entity: EntityId(1),
        entity_kind: EntityKind::Host,
        descriptor: DESC_PRESSURE,
        source: SourceId(1),
        source_generation: 1,
        sequence,
        observed_host_ns: time_ns,
        expires_host_ns: time_ns + 5_000_000_000,
        value: Some(FactValue::Scalar {
            value: 0.2 + ((sequence % 7) as f64 * 0.01),
        }),
        quality: ObservationQuality::Direct,
        confidence: 1.0,
        evidence: None,
    }
}

fn cpu_us() -> u64 {
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    if unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut usage) } != 0 {
        return 0;
    }
    fn micros(tv: libc::timeval) -> u64 {
        (tv.tv_sec as u64)
            .saturating_mul(1_000_000)
            .saturating_add(tv.tv_usec as u64)
    }
    micros(usage.ru_utime).saturating_add(micros(usage.ru_stime))
}

fn own_rss_bytes() -> Option<u64> {
    let mut system = sysinfo::System::new();
    let pid = sysinfo::Pid::from_u32(std::process::id());
    system.refresh_process(pid);
    system.process(pid).map(|p| p.memory())
}

fn percentile(mut values: Vec<u64>, q: f64) -> u64 {
    values.sort_unstable();
    let index = ((values.len() - 1) as f64 * q).round() as usize;
    values[index]
}

#[test]
fn benchmark_typed_understanding_cpu_rss_forecast_and_noaction() {
    let graph = CapabilityGraph::try_new(7, "bench", vec![]).unwrap();
    let now = apollo_engine::engine::daemon_helpers::shared_host_monotonic_ns().unwrap_or(1);
    let mut results = Vec::new();
    for mode in ["A-baseline", "B-observation", "C-core-noaction"] {
        let mut runtime = MachineUnderstandingRuntime::new(
            identity(1),
            UnderstandingOrigin {
                installation_id: 7,
                schema_version: 1,
            },
        );
        let permit = runtime
            .authorize_source(SourceId(1), 1, 1, &[DescriptorId(DESC_PRESSURE.0)], true)
            .unwrap();
        let mut cognitive = CognitiveRuntime::new(CognitiveRollout::Shadow);
        let mut times = Vec::with_capacity(N as usize);
        let mut no_action = 0_u64;
        let cpu_start = cpu_us();
        let rss_start = own_rss_bytes();
        for sequence in 1..=N {
            let tick = Instant::now();
            let revision = sequence + 1;
            // Virtual 1-second sample cadence matches the declared forecast
            // horizon, without sleeping or modifying the user's daemon.
            let t = now.saturating_add(sequence.saturating_mul(1_000_000_000));
            if mode != "A-baseline" {
                runtime.advance(UnderstandingCycleInput {
                    identity: identity(revision),
                    now_host_ns: t,
                    workload: WorkloadClass::Idle,
                    cycle_p95_ms: Some(45.0),
                    optional_work_allowed: true,
                });
                let disposition = runtime.ingest(&permit, sample(sequence, t), t);
                black_box(disposition);
                let view = runtime.advance(UnderstandingCycleInput {
                    identity: identity(revision),
                    now_host_ns: t,
                    workload: WorkloadClass::Idle,
                    cycle_p95_ms: Some(45.0),
                    optional_work_allowed: true,
                });
                black_box(view.answer(UnderstandingQuery::KnowledgeGaps));
                if mode == "C-core-noaction" {
                    let world = WorldStateSnapshot::new(
                        identity(revision).world,
                        sequence,
                        FeatureStore::try_new(1, Vec::new()).unwrap(),
                    )
                    .unwrap();
                    let state = UnifiedState::encode(
                        &world,
                        &graph,
                        UnifiedStateInputs {
                            generation: GenerationId(0),
                            understanding: Some(view.projection.clone()),
                            ..UnifiedStateInputs::default()
                        },
                    )
                    .unwrap();
                    let output = cognitive.decide(CognitiveRequest {
                        state: Some(state),
                        ..CognitiveRequest::default()
                    });
                    if output
                        .plan
                        .as_ref()
                        .is_none_or(|plan| plan.decisions.is_empty())
                    {
                        no_action = no_action.saturating_add(1);
                    }
                    assert_eq!(output.status.effects, 0);
                }
            } else {
                black_box(sample(sequence, t));
            }
            times.push(tick.elapsed().as_nanos().min(u128::from(u64::MAX)) as u64);
        }
        let cpu_used_us = cpu_us().saturating_sub(cpu_start);
        let rss_end = own_rss_bytes();
        let p50 = percentile(times.clone(), 0.5);
        let p95 = percentile(times.clone(), 0.95);
        let p99 = percentile(times, 0.99);
        results.push(serde_json::json!({
            "mode": mode,
            "cycles": N,
            "p50_cycle_us": p50 as f64 / 1000.0,
            "p95_cycle_us": p95 as f64 / 1000.0,
            "p99_cycle_us": p99 as f64 / 1000.0,
            "cpu_time_us": cpu_used_us,
            "rss_start_bytes": rss_start,
            "rss_end_bytes": rss_end,
            "no_action": no_action,
            "forecast_resolved": runtime.snapshot().self_model.forecast_resolved,
            "forecast_scores": runtime.snapshot().forecast_scores,
            "verified_effect": runtime.snapshot().self_model.verified_benefit,
        }));
        if mode == "C-core-noaction" {
            assert_eq!(no_action, N);
        }
    }
    println!(
        "MACHINE_UNDERSTANDING_BENCHMARK={}",
        serde_json::to_string(&results).unwrap()
    );
}

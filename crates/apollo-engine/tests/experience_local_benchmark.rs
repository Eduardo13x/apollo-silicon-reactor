//! Bounded local Task 6 overhead only. No daemon, sysctl, app control or GPU.
//! The ABBA NoAction baseline does no evidence processing; neither arm is an
//! actual user-experience control/treatment experiment or earns Gold.

use std::{hint::black_box, time::Instant};

use apollo_engine::engine::{
    capability_graph::CapabilityGraph,
    experience_dynamics::*,
    installation_identity::InstallationId,
    perceptual_experience::ExperienceGranularity,
    rsi::GenerationId,
    telemetry_medallion::{HardwareRegime, TelemetryMedallion},
    unified_cognitive_state::{ExperienceProjection, UnifiedState, UnifiedStateInputs},
    world_model::WorldModel,
    world_state::{FeatureStore, WorldIdentity, WorldStateSnapshot},
};

fn world() -> WorldIdentity {
    WorldIdentity {
        daemon_epoch: 5,
        revision: 7,
        session_revision: 1,
        capability_revision: 3,
        ..Default::default()
    }
}

fn local_fixture(sequence: u64) -> ExperienceTrace {
    let start = sequence * 1_000_000_000;
    ExperienceTrace {
        schema_version: 1,
        identity: world(),
        context: ExperienceContextKey {
            foreground: 50,
            workload: 0,
            source: [5; 16],
            surface: Some([6; 16]),
            activity: Some([7; 16]),
            mode: 1,
            granularity: ExperienceGranularity::Individual,
            hardware: [4, 4, 16],
            source_version: 1,
            policy_version: 1,
            pressure_band: 1,
            thermal_band: 1,
        },
        source_epoch: 5,
        sequence,
        episode_id: [sequence as u8; 16],
        clock_domain: [3; 16],
        source: ExperienceTraceSource::NativeCooperative,
        clock: ExperienceClock::HostMonotonic { error_ns: 100_000 },
        started_ns: start,
        finished_ns: start + 100_000_000,
        received_at_host_ns: start + 101_000_000,
        quality: 0.95,
        stages: vec![ExperienceStage {
            id: 1,
            parent: None,
            parent_link: ExperienceParentLink::ExplicitTrace,
            kind: ExperienceStageKind::WorkerElapsed,
            evidence: ExperienceStageEvidence::Direct,
            started_ns: Some(start),
            finished_ns: Some(start + 70_000_000),
        }],
    }
}

#[cfg(unix)]
fn process_usage() -> Option<(u64, u64, u64)> {
    let mut usage = std::mem::MaybeUninit::<libc::rusage>::uninit();
    // Local process metrics only, no OS mutation or child daemon required.
    if unsafe { libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) } != 0 {
        return None;
    }
    let usage = unsafe { usage.assume_init() };
    let micros = |time: libc::timeval| {
        (time.tv_sec.max(0) as u64)
            .saturating_mul(1_000_000)
            .saturating_add(time.tv_usec.max(0) as u64)
    };
    let rss = usage.ru_maxrss.max(0) as u64;
    #[cfg(target_os = "macos")]
    let peak_rss_bytes = rss;
    #[cfg(not(target_os = "macos"))]
    let peak_rss_bytes = rss.saturating_mul(1024);
    Some((
        micros(usage.ru_utime),
        micros(usage.ru_stime),
        peak_rss_bytes,
    ))
}

fn pct(values: &mut [u128], fraction: f64) -> u128 {
    values.sort_unstable();
    let index = ((values.len() as f64 * fraction).ceil() as usize)
        .saturating_sub(1)
        .min(values.len() - 1);
    values[index]
}

#[test]
fn noaction_vs_inprocess_observational_core_overhead_abba() {
    // 128 deterministic local test stages, all fixtures built outside timed
    // sections. A and B compare extra computation, not saved app milliseconds.
    let fixtures: Vec<_> = (1..=128).map(local_fixture).collect();
    let snapshot =
        WorldStateSnapshot::new(world(), 0, FeatureStore::try_new(1, vec![0.2]).unwrap()).unwrap();
    let graph = CapabilityGraph::try_new(3, "bench-fixture", vec![]).unwrap();
    let mut noaction_ns = Vec::new();
    let mut observation_ns = Vec::new();
    let before_cpu = process_usage();
    for repetition in 0..16 {
        // ABBA against order/warmup. NoAction doesn't ingest a receipt; the
        // candidate never actuates, but does pay the observation/Core cost.
        let observed = matches!(repetition % 4, 1 | 2);
        let started = Instant::now();
        if observed {
            let mut owner = TelemetryMedallion::new(InstallationId(51));
            owner.bind_live_hardware(HardwareRegime {
                p_core_count: 4,
                e_core_count: 4,
                ram_gib: 16,
            });
            for trace in &fixtures {
                owner.observe_experience_trace(trace, world()).unwrap();
            }
            let mut model = WorldModel::default();
            model.attach_context(owner.trusted_view());
            let now_ns = fixtures.last().unwrap().received_at_host_ns;
            let stage = model.experience_snapshot(world(), now_ns).unwrap();
            let core = UnifiedState::encode(
                &snapshot,
                &graph,
                UnifiedStateInputs {
                    generation: GenerationId(1),
                    experience: Some(ExperienceProjection {
                        snapshot: stage,
                        now_ns,
                    }),
                    ..Default::default()
                },
            )
            .unwrap();
            let hypothesis = core.experience_hypothesis(world(), now_ns);
            let decision = estimate_experience_preparation(
                hypothesis,
                None,
                ExperiencePreparationCosts::default(),
                world(),
                stage.context,
                now_ns,
                10.0,
            );
            assert_eq!(decision.mode, ExperiencePreparationMode::NoAction);
            assert!(!decision.permits_actuation);
            assert_eq!(owner.metrics().gold_total, 0);
            assert_eq!(owner.metrics().actuator_issued_total, 0);
            assert!(owner.snapshot().experience_dynamics.is_some());
            black_box((decision, owner.metrics().experience_dynamics));
        } else {
            for trace in &fixtures {
                black_box(trace.sequence);
                black_box(trace.stages[0].finished_ns);
            }
        }
        let elapsed_ns_per_event = started.elapsed().as_nanos() / fixtures.len() as u128;
        if observed {
            observation_ns.push(elapsed_ns_per_event);
        } else {
            noaction_ns.push(elapsed_ns_per_event);
        }
    }
    let after_cpu = process_usage();
    eprintln!(
        "local ABBA fixture-only events_per_run=128 runs=16 unit=ns/event noaction_p50={} noaction_p95={} observe_core_p50={} observe_core_p95={}",
        pct(&mut noaction_ns, 0.50),
        pct(&mut noaction_ns, 0.95),
        pct(&mut observation_ns, 0.50),
        pct(&mut observation_ns, 0.95),
    );
    if let (Some(before), Some(after)) = (before_cpu, after_cpu) {
        eprintln!(
            "local ABBA process CPU_user_delta_us={} CPU_sys_delta_us={} peak_RSS_bytes={} (process high-water, not incremental cost)",
            after.0.saturating_sub(before.0),
            after.1.saturating_sub(before.1),
            after.2,
        );
    }
}

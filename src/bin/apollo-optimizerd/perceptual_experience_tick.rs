use apollo_engine::collector::SystemSnapshot;
use apollo_engine::engine::perceptual_experience::PerceptualEvidenceHistory;
use apollo_engine::engine::perceptual_regime::{self as perc, ContentionSnapshot};
use apollo_engine::engine::types::RuntimeMetrics;

/// Bridge the in-process WebFlow clock to the Core's shared host clock.
pub fn ingest_native_experience(
    owner: &mut apollo_engine::engine::telemetry_medallion::TelemetryMedallion,
    observation: &apollo_engine::engine::perceptual::types::PerceptualObservation,
    sequence: u64,
    world: apollo_engine::engine::world_state::WorldIdentity,
    now_ms: u64,
) -> Result<(), apollo_engine::engine::experience_dynamics::ExperienceError> {
    use apollo_engine::engine::{
        daemon_helpers::shared_host_monotonic_ns,
        experience_dynamics::{ExperienceClock, ExperienceError},
        webflow_types::webflow_monotonic_ms,
    };
    let before = shared_host_monotonic_ns().ok_or(ExperienceError::ClockMismatch)?;
    let source_now_ns = webflow_monotonic_ms()
        .checked_mul(1_000_000)
        .ok_or(ExperienceError::ClockMismatch)?;
    let after = shared_host_monotonic_ns().ok_or(ExperienceError::ClockMismatch)?;
    let error_ns = after
        .checked_sub(before)
        .and_then(|span| span.checked_add(1_000_000))
        .ok_or(ExperienceError::ClockMismatch)?;
    let host_offset_ns = i64::try_from(i128::from(after) - i128::from(source_now_ns))
        .map_err(|_| ExperienceError::ClockMismatch)?;
    ingest_native_experience_at(
        owner,
        observation,
        sequence,
        world,
        now_ms,
        ExperienceClock::Calibrated {
            host_offset_ns,
            error_ns,
            calibrated_at_host_ns: after,
        },
        after,
    )
}

/// The native producer's eight-second aggregate supports slow normality only.
#[allow(clippy::too_many_arguments)]
fn ingest_native_experience_at(
    owner: &mut apollo_engine::engine::telemetry_medallion::TelemetryMedallion,
    observation: &apollo_engine::engine::perceptual::types::PerceptualObservation,
    sequence: u64,
    world: apollo_engine::engine::world_state::WorldIdentity,
    now_ms: u64,
    clock: apollo_engine::engine::experience_dynamics::ExperienceClock,
    received_host_ns: u64,
) -> Result<(), apollo_engine::engine::experience_dynamics::ExperienceError> {
    use apollo_engine::engine::experience_dynamics::*;
    use apollo_engine::engine::perceptual::types::{
        PerceptualObservation, ProducerKind, QUALITY_SCALE,
    };
    use apollo_engine::engine::perceptual_experience::ExperienceGranularity;
    let ExperienceClock::Calibrated {
        calibrated_at_host_ns,
        error_ns,
        ..
    } = clock
    else {
        return Err(ExperienceError::ClockMismatch);
    };
    if calibrated_at_host_ns > received_host_ns
        || received_host_ns - calibrated_at_host_ns > MAX_CHAIN_AGE_NS
        || error_ns > MAX_CHAIN_CLOCK_ERROR_NS
    {
        return Err(ExperienceError::ClockMismatch);
    }
    let PerceptualObservation::PerceptualWindow(window) = observation else {
        return Err(ExperienceError::InvalidFrame);
    };
    if window.header.producer_kind != ProducerKind::MacOsObserver
        || window.signal_count == 0
        || !observation.admits_to_aggregate()
        || window.header.observed_at_ms > now_ms
    {
        return Err(ExperienceError::InvalidFrame);
    }
    let hardware = owner
        .experience_hardware()
        .ok_or(ExperienceError::UnknownOrigin)?;
    let context = ExperienceContextKey {
        foreground: window
            .header
            .scope
            .context_hash
            .ok_or(ExperienceError::InvalidFrame)?
            .0,
        workload: world.workload_id,
        source: window.header.scope.producer_session_id.bytes(),
        surface: window.header.scope.surface_session_id.map(|id| id.bytes()),
        activity: window.header.scope.activity_session_id.map(|id| id.bytes()),
        mode: 3,
        granularity: ExperienceGranularity::ProxyWindow,
        hardware,
        source_version: 1,
        policy_version: 1,
        pressure_band: 0,
        thermal_band: 0,
    };
    owner.observe_experience(
        &ExperienceFrame {
            schema_version: 1,
            identity: world,
            context,
            source_epoch: world.daemon_epoch,
            sequence,
            observed_at_ns: clock
                .host_time(
                    window
                        .header
                        .observed_at_ms
                        .checked_mul(1_000_000)
                        .ok_or(ExperienceError::InvalidFrame)?,
                )
                .ok_or(ExperienceError::ClockMismatch)?,
            received_at_ns: received_host_ns,
            quality: f64::from(window.header.quality.overall_q()) / f64::from(QUALITY_SCALE),
            values: vec![ExperienceValue {
                id: NATIVE_SLUGGISHNESS,
                version: 1,
                unit: ExperienceUnit::Fraction,
                precision: ExperiencePrecision::Proxy,
                value: f64::from(window.sluggishness_q) / f64::from(QUALITY_SCALE),
                aggregation_ns: u64::from(window.window_ms) * 1_000_000,
                clock_error_ns: error_ns,
                observed_at_ns: None,
            }],
        },
        world,
    )
}

/// First production direct episode: Apollo can measure its own time spent
/// admitting one native observation. This is NOT app input-to-presentation,
/// an OS scheduler wait, or the overall cycle. Unknown resource context stays
/// unavailable and cannot enter measured-stage normality.
/// The individual freshness/acceptance flags are deliberately kept distinct
/// at the trust boundary; grouping them without validation must not make an
/// unavailable sensor look like a known zero.
#[allow(clippy::too_many_arguments)]
pub fn record_self_observation_cost(
    owner: &mut apollo_engine::engine::telemetry_medallion::TelemetryMedallion,
    snapshot: &SystemSnapshot,
    world: apollo_engine::engine::world_state::WorldIdentity,
    cycle: u64,
    started_host_ns: u64,
    finished_host_ns: u64,
    accepted: bool,
    pressure_fresh: bool,
    thermal_fresh: bool,
) -> Result<(), apollo_engine::engine::experience_dynamics::ExperienceError> {
    use apollo_engine::engine::experience_dynamics::*;
    use apollo_engine::engine::perceptual_experience::ExperienceGranularity;
    let hardware = owner
        .experience_hardware()
        .ok_or(ExperienceError::UnknownOrigin)?;
    let pressure = snapshot.pressure.memory_pressure;
    let pressure_band = if pressure_fresh && pressure.is_finite() && (0.0..=1.0).contains(&pressure)
    {
        if pressure < 0.50 {
            1
        } else if pressure < 0.80 {
            2
        } else {
            3
        }
    } else {
        0
    };
    let thermal_band = if thermal_fresh {
        match snapshot.pressure.thermal_level.as_str() {
            "nominal" => 1,
            "fair" => 2,
            "serious" | "critical" => 3,
            _ => 0,
        }
    } else {
        0
    };
    let mut episode_id = [0u8; 16];
    episode_id[..8].copy_from_slice(&world.daemon_epoch.to_le_bytes());
    episode_id[8..].copy_from_slice(&cycle.to_le_bytes());
    let trace = ExperienceTrace {
        schema_version: 1,
        identity: world,
        context: ExperienceContextKey {
            foreground: 1,
            workload: world.workload_id,
            source: [0xA4; 16],
            surface: None,
            activity: None,
            mode: if accepted { 1 } else { 2 },
            granularity: ExperienceGranularity::Individual,
            hardware,
            source_version: 1,
            policy_version: 1,
            pressure_band,
            thermal_band,
        },
        source_epoch: world.daemon_epoch,
        sequence: cycle,
        episode_id,
        clock_domain: [0xC4; 16],
        source: ExperienceTraceSource::DaemonSelf,
        clock: ExperienceClock::HostMonotonic { error_ns: 1_000 },
        started_ns: started_host_ns,
        finished_ns: finished_host_ns,
        received_at_host_ns: apollo_engine::engine::daemon_helpers::shared_host_monotonic_ns()
            .ok_or(ExperienceError::ClockMismatch)?,
        quality: 1.0,
        stages: vec![ExperienceStage {
            id: 1,
            parent: None,
            parent_link: ExperienceParentLink::ExplicitTrace,
            kind: ExperienceStageKind::CoreObservation,
            evidence: ExperienceStageEvidence::Direct,
            started_ns: Some(started_host_ns),
            finished_ns: Some(finished_host_ns),
        }],
    };
    owner.observe_experience_trace(&trace, world).map(|_| ())
}

/// Reuse the current collected snapshot; never sample the OS again for analysis.
pub fn capture_context(
    snapshot: &SystemSnapshot,
    foreground: Option<&str>,
) -> Option<ContentionSnapshot> {
    let foreground = foreground.filter(|name| !name.is_empty())?;
    if !snapshot.pressure.memory_pressure.is_finite() {
        return None;
    }
    let processes: Vec<_> = snapshot
        .top_processes
        .iter()
        .take(64)
        .map(|process| {
            (
                process.pid,
                process.name.clone(),
                f64::from(process.cpu_usage),
                0,
            )
        })
        .collect();
    let mut context = perc::snapshot_from_processes(
        perc::stable_name_hash(foreground),
        &processes,
        |name| {
            if apollo_engine::engine::safety::is_boost_forbidden(name) {
                Some(perc::IneligibilityReason::BrowserFamily)
            } else if apollo_engine::engine::decide_actions::is_interactive_app_name(name) {
                Some(perc::IneligibilityReason::Interactive)
            } else {
                None
            }
        },
        f64::from(snapshot.cpu.global_usage),
        snapshot.pressure.memory_pressure,
        &snapshot.pressure.thermal_level,
    );
    // A top-process list cannot prove another family was absent.
    context.contenders_complete = false;
    Some(context)
}

pub fn publish_metrics(
    metrics: &mut RuntimeMetrics,
    history: &PerceptualEvidenceHistory,
    associations: &[perc::ObservationalAssociation],
    association_revision: u64,
) {
    metrics.perceptual_experience = history.metrics;
    metrics.perceptual_assoc_family.clear();
    metrics.perceptual_assoc_verdict.clear();
    metrics.perceptual_assoc_delta_ms = 0;
    metrics.perceptual_assoc_component.clear();
    metrics.perceptual_assoc_samples_with = 0;
    metrics.perceptual_assoc_samples_without = 0;
    metrics.perceptual_assoc_confidence_q = 0;
    metrics.perceptual_assoc_actionable = false;
    if association_revision != history.metrics.invalidation_revision {
        return;
    }
    if let Some(strongest) = associations
        .iter()
        .max_by_key(|item| (item.confidence_q, item.delta_ms.unsigned_abs()))
    {
        metrics.perceptual_assoc_family = strongest.contender_family.clone();
        metrics.perceptual_assoc_verdict = strongest.verdict.as_str().to_string();
        metrics.perceptual_assoc_delta_ms = strongest.delta_ms;
        metrics.perceptual_assoc_component = strongest
            .worst_component
            .map(|kind| kind.as_str().to_string())
            .unwrap_or_default();
        metrics.perceptual_assoc_samples_with = strongest.samples_with;
        metrics.perceptual_assoc_samples_without = strongest.samples_without;
        metrics.perceptual_assoc_confidence_q = strongest.confidence_q;
        metrics.perceptual_assoc_actionable = strongest.actionable;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_clock_refuses_uncertain_future_stale_overflow_and_replayed_observations() {
        use apollo_engine::engine::{
            experience_dynamics::{ExperienceClock, ExperienceError},
            installation_identity::InstallationId,
            perceptual::adapters::{
                macos_observer::{ForegroundResponseSample, MacOsGenericObservationAdapter},
                PerceptualAdapter,
            },
            perceptual::types::{MonotonicMillis, PerceptualId},
            telemetry_medallion::{HardwareRegime, TelemetryMedallion},
            world_state::WorldIdentity,
        };
        let mut adapter = MacOsGenericObservationAdapter::new(PerceptualId([1; 16]));
        adapter.observe(
            ForegroundResponseSample {
                foreground_hash: 10,
                perceptual_latency_score: 0.2,
                fluidity_score: 0.9,
                human_active: true,
            },
            1,
        );
        let envelope = adapter.close_window(8001).unwrap();
        let sequence = envelope.sequence;
        let observations = adapter.normalize(envelope, MonotonicMillis(8001));
        let world = WorldIdentity {
            daemon_epoch: 8,
            revision: 1,
            capability_revision: 2,
            ..Default::default()
        };
        let now = 100_000_000_000;
        let good = ExperienceClock::Calibrated {
            host_offset_ns: 91_999_000_000,
            error_ns: 1000,
            calibrated_at_host_ns: now,
        };
        let mut owner = TelemetryMedallion::new(InstallationId(5));
        owner.bind_live_hardware(HardwareRegime {
            p_core_count: 4,
            e_core_count: 4,
            ram_gib: 16,
        });
        for bad in [
            ExperienceClock::ProducerLocal,
            ExperienceClock::Calibrated {
                calibrated_at_host_ns: now + 1,
                host_offset_ns: 91_999_000_000,
                error_ns: 1000,
            },
            ExperienceClock::Calibrated {
                calibrated_at_host_ns: now - 30_000_000_001,
                host_offset_ns: 91_999_000_000,
                error_ns: 1000,
            },
            ExperienceClock::Calibrated {
                calibrated_at_host_ns: now,
                host_offset_ns: 91_999_000_000,
                error_ns: 5_000_001,
            },
            ExperienceClock::Calibrated {
                calibrated_at_host_ns: now,
                host_offset_ns: i64::MAX,
                error_ns: 1000,
            },
            ExperienceClock::Calibrated {
                calibrated_at_host_ns: now,
                host_offset_ns: i64::MIN,
                error_ns: 1000,
            },
        ] {
            assert!(ingest_native_experience_at(
                &mut owner,
                &observations[0],
                sequence,
                world,
                8001,
                bad,
                now
            )
            .is_err());
            assert_eq!(owner.metrics().experience_dynamics.frames, 0);
        }
        assert!(ingest_native_experience_at(
            &mut owner,
            &observations[0],
            sequence,
            world,
            8000,
            good,
            now
        )
        .is_err());
        ingest_native_experience_at(
            &mut owner,
            &observations[0],
            sequence,
            world,
            8001,
            good,
            now,
        )
        .unwrap();
        assert_eq!(
            ingest_native_experience_at(
                &mut owner,
                &observations[0],
                sequence,
                world,
                8001,
                good,
                now
            ),
            Err(ExperienceError::Replay)
        );
        assert_eq!(owner.metrics().experience_dynamics.frames, 1);
    }

    #[test]
    fn a_real_native_window_reaches_the_existing_world_model_as_a_slow_proxy() {
        use apollo_engine::engine::{
            installation_identity::InstallationId,
            perceptual::adapters::{
                macos_observer::{ForegroundResponseSample, MacOsGenericObservationAdapter},
                PerceptualAdapter,
            },
            perceptual::types::MonotonicMillis,
            telemetry_medallion::{HardwareRegime, TelemetryMedallion},
            world_model::WorldModel,
            world_state::WorldIdentity,
        };
        let mut owner = TelemetryMedallion::new(InstallationId(5));
        owner.bind_live_hardware(HardwareRegime {
            p_core_count: 4,
            e_core_count: 4,
            ram_gib: 16,
        });
        let mut adapter = MacOsGenericObservationAdapter::new(
            apollo_engine::engine::perceptual::types::PerceptualId([1; 16]),
        );
        adapter.observe(
            ForegroundResponseSample {
                foreground_hash: 10,
                perceptual_latency_score: 0.4,
                fluidity_score: 0.9,
                human_active: true,
            },
            1,
        );
        let envelope = adapter.close_window(8_001).unwrap();
        let sequence = envelope.sequence;
        let observations = adapter.normalize(envelope, MonotonicMillis(8_001));
        let world = WorldIdentity {
            daemon_epoch: 8,
            revision: 1,
            capability_revision: 2,
            ..Default::default()
        };
        let host_now = apollo_engine::engine::daemon_helpers::shared_host_monotonic_ns().unwrap();
        let clock = apollo_engine::engine::experience_dynamics::ExperienceClock::Calibrated {
            host_offset_ns: i64::try_from(i128::from(host_now) - 8_001_000_000).unwrap(),
            error_ns: 1_000_000,
            calibrated_at_host_ns: host_now,
        };
        ingest_native_experience_at(
            &mut owner,
            &observations[0],
            sequence,
            world,
            8_001,
            clock,
            host_now,
        )
        .unwrap();
        assert_eq!(owner.metrics().experience_dynamics.frames, 1);
        let mut model = WorldModel::default();
        model.attach_context(owner.trusted_view());
        let snapshot = model
            .experience_snapshot(world, host_now)
            .expect("native proxy must share the Core host clock");
        let signal = snapshot.signals.iter().flatten().next().unwrap();
        assert_eq!(
            signal.precision,
            apollo_engine::engine::experience_dynamics::ExperiencePrecision::Proxy
        );
        assert!(signal.scales[0].is_none());
        assert!(signal.scales[1].is_none());
        assert!(signal.scales[2].is_some());
        // Run the actual native observer's PROXY through the same Core encoder
        // and advice comparison as production. It must never become a Direct
        // app-stage bottleneck or justify an actuator/Gold claim.
        use apollo_engine::engine::{
            capability_graph::CapabilityGraph,
            experience_dynamics::{
                estimate_experience_preparation, ExperiencePreparationCosts,
                ExperiencePreparationMode, ExperienceReadinessReason, ExperienceReadinessStatus,
            },
            rsi::GenerationId,
            unified_cognitive_state::{ExperienceProjection, UnifiedState, UnifiedStateInputs},
            world_state::{FeatureStore, WorldStateSnapshot},
        };
        let readiness = ExperienceReadinessStatus::observe(Some(&snapshot), world, host_now);
        assert_eq!(readiness.reason, ExperienceReadinessReason::ProxyOnly);
        let state_snapshot =
            WorldStateSnapshot::new(world, 0, FeatureStore::try_new(1, vec![0.2]).unwrap())
                .unwrap();
        let graph = CapabilityGraph::try_new(2, "native-proxy-test", vec![]).unwrap();
        let core = UnifiedState::encode(
            &state_snapshot,
            &graph,
            UnifiedStateInputs {
                generation: GenerationId(1),
                experience: Some(ExperienceProjection {
                    snapshot,
                    now_ns: host_now,
                }),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(core.experience_hypothesis(world, host_now).is_none());
        let advice = estimate_experience_preparation(
            None,
            None,
            ExperiencePreparationCosts::default(),
            world,
            snapshot.context,
            host_now,
            10.0,
        );
        assert_eq!(advice.mode, ExperiencePreparationMode::NoAction);
        assert!(!advice.permits_actuation);
        assert_eq!(owner.metrics().gold_total, 0);
        assert_eq!(owner.metrics().actuator_issued_total, 0);
        owner.invalidate_experience();
        model.attach_context(owner.trusted_view());
        assert!(model.experience_snapshot(world, host_now).is_none());
    }

    #[test]
    fn invalidated_or_paused_history_never_publishes_cached_support() {
        let mut metrics = RuntimeMetrics::default();
        let mut history = PerceptualEvidenceHistory::default();
        history.metrics.schema_version = 1;
        history.metrics.retained = 1;
        history.metrics.invalidation_revision = 2;
        let association = perc::ObservationalAssociation {
            cohort: perc::AssociationCohort::default(),
            contender_family: "worker".into(),
            actionable: true,
            samples_with: 12,
            samples_without: 12,
            median_with_ms: Some(300),
            median_without_ms: Some(100),
            delta_ms: 200,
            worst_component: None,
            component_delta_ms: 0,
            confidence_q: 800,
            verdict: perc::AssociationVerdict::Observed,
        };
        publish_metrics(
            &mut metrics,
            &history,
            std::slice::from_ref(&association),
            2,
        );
        assert_eq!(metrics.perceptual_assoc_family, "worker");
        publish_metrics(
            &mut metrics,
            &history,
            std::slice::from_ref(&association),
            1,
        );
        assert!(metrics.perceptual_assoc_family.is_empty());
        assert_eq!(metrics.perceptual_assoc_confidence_q, 0);
        history.clear();
        publish_metrics(&mut metrics, &history, &[association], 2);
        assert!(metrics.perceptual_assoc_verdict.is_empty());
        assert_eq!(metrics.perceptual_experience.retained, 0);
        assert_eq!(metrics.perceptual_assoc_samples_with, 0);
    }
}

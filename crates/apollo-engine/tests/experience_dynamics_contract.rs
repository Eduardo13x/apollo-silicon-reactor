use apollo_engine::engine::experience_dynamics::*;
use apollo_engine::engine::{
    installation_identity::InstallationId, perceptual_experience::ExperienceGranularity,
    world_state::WorldIdentity,
};

fn descriptor(id: u16) -> ExperienceSignalDescriptor {
    ExperienceSignalDescriptor {
        schema_version: 1,
        id: ExperienceSignalId(id),
        version: 1,
        unit: ExperienceUnit::Fraction,
        precision: ExperiencePrecision::Sampled,
        direction: ExperiencePreference::Lower,
        minimum: 0.0,
        maximum: 1.0,
        max_age_ns: 10_000_000_000,
        cost_class: 0,
    }
}

fn identity() -> WorldIdentity {
    WorldIdentity {
        daemon_epoch: 3,
        revision: 4,
        session_revision: 1,
        capability_revision: 7,
        ..Default::default()
    }
}

fn frame(sequence: u64, ns: u64, value: f64) -> ExperienceFrame {
    ExperienceFrame {
        schema_version: 1,
        identity: identity(),
        source_epoch: 1,
        sequence,
        context: ExperienceContextKey {
            foreground: 10,
            workload: 0,
            source: [1; 16],
            surface: None,
            activity: None,
            mode: 0,
            granularity: ExperienceGranularity::Individual,
            hardware: [4, 4, 16],
            source_version: 1,
            policy_version: 1,
            pressure_band: 0,
            thermal_band: 0,
        },
        observed_at_ns: ns,
        received_at_ns: ns,
        quality: 1.0,
        values: vec![ExperienceValue {
            observed_at_ns: None,
            id: ExperienceSignalId(100),
            version: 1,
            unit: ExperienceUnit::Fraction,
            precision: ExperiencePrecision::Sampled,
            value,
            aggregation_ns: 1_000_000,
            clock_error_ns: 1_000,
        }],
    }
}

fn model() -> ExperienceDynamics {
    let mut model = ExperienceDynamics::new(InstallationId(5));
    model.register(descriptor(100)).unwrap();
    model
}

fn summary(model: &ExperienceDynamics, frame: &ExperienceFrame) -> ExperienceSignalSummary {
    model
        .snapshot(frame.identity, frame.context, frame.received_at_ns)
        .unwrap()
        .signals
        .into_iter()
        .flatten()
        .find(|s| s.id == ExperienceSignalId(100))
        .unwrap()
}

#[test]
fn irregular_cadence_uses_elapsed_time_without_zero_bootstrap_bias() {
    let mut model = model();
    let first = frame(1, 1_000_000_000, 0.2);
    model.ingest(&first, identity()).unwrap();
    assert_eq!(summary(&model, &first).scales[0].unwrap().mean, 0.2);
    let next = frame(2, 1_250_000_000, 0.6);
    model.ingest(&next, identity()).unwrap();
    let values = summary(&model, &next);
    assert!((values.scales[0].unwrap().mean - 0.4).abs() < 1e-12);
    assert!(values.scales[1].unwrap().mean < 0.22);
    assert!(values.scales[2].unwrap().mean < 0.201);
}

#[test]
fn proxy_windows_never_claim_millisecond_or_fast_second_resolution() {
    let mut model = model();
    let mut input = frame(1, 9_000_000_000, 0.5);
    input.context.granularity = ExperienceGranularity::ProxyWindow;
    input.values[0].aggregation_ns = 8_000_000_000;
    model.ingest(&input, identity()).unwrap();
    let value = summary(&model, &input);
    assert!(value.scales[0].is_none());
    assert!(value.scales[1].is_none());
    assert!(value.scales[2].is_some());
}

#[test]
fn invalid_second_signal_rejects_whole_frame_and_does_not_consume_sequence() {
    let mut model = model();
    let mut bad = frame(1, 1_000_000, 0.0);
    let mut extra = bad.values[0];
    extra.id = ExperienceSignalId(999);
    bad.values.push(extra);
    assert_eq!(
        model.ingest(&bad, identity()),
        Err(ExperienceError::UnknownSignal)
    );
    assert_eq!(model.status().cells, 0);
    bad.values.pop();
    model.ingest(&bad, identity()).unwrap();
    assert_eq!(summary(&model, &bad).current, 0.0);
    assert_eq!(model.ingest(&bad, identity()), Err(ExperienceError::Replay));
}

#[test]
fn support_requires_eight_fresh_samples_and_surprise_is_not_an_action() {
    let mut model = model();
    for seq in 1..=7 {
        model
            .ingest(&frame(seq, seq * 250_000_000, 0.2), identity())
            .unwrap();
    }
    assert!(
        !summary(&model, &frame(7, 7 * 250_000_000, 0.2)).scales[0]
            .unwrap()
            .supported
    );
    let last = frame(8, 8 * 250_000_000, 0.8);
    model.ingest(&last, identity()).unwrap();
    let fast = summary(&model, &last).scales[0].unwrap();
    assert!(fast.supported);
    assert!(fast.surprise.unwrap() > 0.5);
}

#[test]
fn restore_preserves_priors_but_not_live_support_or_freshness() {
    let mut model = model();
    for seq in 1..=8 {
        model
            .ingest(&frame(seq, seq * 250_000_000, 0.2), identity())
            .unwrap();
    }
    let saved = model.checkpoint().unwrap();
    let mut restored = ExperienceDynamics::restore(InstallationId(5), &saved).unwrap();
    let mut input = frame(9, 3_000_000_000, 0.8);
    assert!(restored
        .snapshot(identity(), input.context, input.received_at_ns)
        .is_none());
    input.identity.daemon_epoch += 1;
    restored.ingest(&input, input.identity).unwrap();
    let fast = summary(&restored, &input).scales[0].unwrap();
    assert_eq!(fast.live_samples, 1);
    assert!(!fast.supported);
    assert!((fast.mean - 0.26).abs() < 1e-12);
    assert!(ExperienceDynamics::restore(InstallationId(8), &saved).is_err());
}

#[test]
fn context_and_versions_are_independent_and_absence_does_not_update() {
    let mut model = model();
    let a = frame(1, 250_000_000, 0.1);
    model.ingest(&a, identity()).unwrap();
    let mut b = frame(2, 500_000_000, 0.9);
    b.context.foreground = 22;
    model.ingest(&b, identity()).unwrap();
    assert_eq!(summary(&model, &a).current, 0.1);
    assert_eq!(summary(&model, &b).current, 0.9);
    let mut new = descriptor(100);
    new.version = 2;
    new.unit = ExperienceUnit::Percent;
    assert_eq!(model.register(new), Ok(RegistryChange::Updated));
    assert_eq!(model.status().cells, 0);
    assert!(model
        .snapshot(identity(), a.context, a.received_at_ns)
        .is_none());
}

#[test]
fn indexed_eviction_and_work_grow_with_frame_width_not_history_squared() {
    let mut model = model();
    for seq in 1..=200u64 {
        let mut input = frame(seq, seq * 250_000_000, 0.1);
        input.context.foreground = seq;
        input.context.source = (seq as u128).to_le_bytes();
        model.ingest(&input, identity()).unwrap();
    }
    let status = model.status();
    assert_eq!(status.cohorts, 64);
    assert_eq!(status.cells, 64);
    assert_eq!(status.streams, 128);
    assert_eq!(status.cohorts_evicted, 136);
    assert_eq!(status.streams_evicted, 72);
    assert!(status.cells_examined <= 1_000);
    assert!(model
        .snapshot(identity(), frame(1, 1, 0.1).context, 50_000_000_000)
        .is_none());
}

#[test]
fn registry_bounds_versions_ranges_and_nonfinite_values_are_strict() {
    let mut registry = ExperienceRegistry::default();
    for id in 1..=64 {
        registry.register(descriptor(id)).unwrap();
    }
    assert_eq!(
        registry.register(descriptor(65)),
        Err(ExperienceError::Capacity)
    );
    let mut bad = descriptor(1);
    bad.minimum = f64::NAN;
    assert_eq!(
        registry.register(bad),
        Err(ExperienceError::InvalidDescriptor)
    );
    bad = descriptor(1);
    bad.schema_version = 2;
    assert_eq!(
        registry.register(bad),
        Err(ExperienceError::InvalidDescriptor)
    );
    bad = descriptor(1);
    bad.version = 2;
    bad.maximum = 2.0;
    assert_eq!(registry.register(bad), Ok(RegistryChange::Updated));
    assert_eq!(
        registry.register(descriptor(1)),
        Err(ExperienceError::IncompatibleDescriptor)
    );
}

#[test]
fn bad_units_precision_reordering_and_oversized_frames_are_atomic() {
    let mut model = model();
    let good = frame(1, 1_000_000_000, 0.0);
    let mut bad = good.clone();
    bad.values[0].value = f64::NAN;
    assert_eq!(
        model.ingest(&bad, identity()),
        Err(ExperienceError::InvalidValue)
    );
    bad = good.clone();
    bad.values[0].unit = ExperienceUnit::Watts;
    assert_eq!(
        model.ingest(&bad, identity()),
        Err(ExperienceError::WrongUnit)
    );
    bad = good.clone();
    bad.values[0].precision = ExperiencePrecision::Direct;
    assert_eq!(
        model.ingest(&bad, identity()),
        Err(ExperienceError::WrongPrecision)
    );
    bad = good.clone();
    bad.values[0].version = 2;
    assert_eq!(
        model.ingest(&bad, identity()),
        Err(ExperienceError::WrongVersion)
    );
    bad = good.clone();
    bad.values.resize(33, good.values[0]);
    assert_eq!(
        model.ingest(&bad, identity()),
        Err(ExperienceError::InvalidFrame)
    );
    assert_eq!(model.status().frames, 0);
    assert_eq!(model.status().cells_updated, 0);
    model.ingest(&good, identity()).unwrap();
    bad = frame(2, 1_000_000_000, 0.3);
    assert_eq!(
        model.ingest(&bad, identity()),
        Err(ExperienceError::NonForwardTime)
    );
    bad.observed_at_ns += 1;
    bad.received_at_ns += 1;
    model.ingest(&bad, identity()).unwrap();
}

#[test]
fn lifecycle_resets_support_but_revision_progress_does_not() {
    let mut model = model();
    let mut input = frame(1, 250_000_000, 0.1);
    for seq in 1..=8 {
        input.sequence = seq;
        input.observed_at_ns = seq * 250_000_000;
        input.received_at_ns = input.observed_at_ns;
        input.identity.revision += 1;
        model.ingest(&input, input.identity).unwrap();
    }
    assert!(summary(&model, &input).scales[0].unwrap().supported);
    let original = input.identity;
    for change in 0..3 {
        input.sequence += 1;
        input.observed_at_ns += 250_000_000;
        input.received_at_ns = input.observed_at_ns;
        match change {
            0 => input.identity.session_revision += 1,
            1 => input.identity.capability_revision += 1,
            _ => input.identity.daemon_epoch += 1,
        }
        model.ingest(&input, input.identity).unwrap();
        assert_eq!(summary(&model, &input).scales[0].unwrap().live_samples, 1);
    }
    assert!(model
        .snapshot(original, input.context, input.received_at_ns)
        .is_none());
    model.invalidate_live();
    assert!(model
        .snapshot(input.identity, input.context, input.received_at_ns)
        .is_none());
    let count = model.status().scope_resets;
    model.invalidate_live();
    assert_eq!(count, model.status().scope_resets);
}

#[test]
fn expiration_identity_pause_and_clock_uncertainty_do_not_become_healthy_zero() {
    let mut model = model();
    let mut input = frame(1, 1_000_000_000, 0.4);
    input.values[0].clock_error_ns = 6_000_000_000;
    model.ingest(&input, identity()).unwrap();
    assert!(summary(&model, &input).scales[0].is_none());
    assert!(summary(&model, &input).scales[1].is_none());
    let snapshot = model
        .snapshot(identity(), input.context, input.received_at_ns)
        .unwrap();
    assert!(snapshot.valid_for(identity(), input.received_at_ns));
    assert!(!snapshot.valid_for(identity(), input.received_at_ns + 11_000_000_000));
    assert!(model
        .snapshot(
            identity(),
            input.context,
            input.received_at_ns + 11_000_000_000
        )
        .is_none());
    let mut sleeping = identity();
    sleeping.sleeping = true;
    assert!(!snapshot.valid_for(sleeping, input.received_at_ns));
    assert_eq!(
        model.ingest(&input, sleeping),
        Err(ExperienceError::Identity)
    );
    let mut stale = identity();
    stale.revision += 3;
    assert!(!snapshot.valid_for(stale, input.received_at_ns));
}

#[test]
fn checkpoint_rejects_future_corrupt_foreign_duplicate_and_oversized_inputs() {
    let mut model = model();
    model.ingest(&frame(1, 1_000_000, 0.3), identity()).unwrap();
    let saved = model.checkpoint().unwrap();
    let bytes = serde_json::to_vec(&saved).unwrap();
    assert_eq!(ExperienceCheckpoint::from_bytes(&bytes).unwrap(), saved);
    let mut bad = saved.clone();
    bad.schema_version = 2;
    assert!(matches!(
        ExperienceDynamics::restore(InstallationId(5), &bad),
        Err(ExperienceError::UnsupportedSchema)
    ));
    bad = saved.clone();
    bad.payload = "{}".into();
    assert!(ExperienceDynamics::restore(InstallationId(5), &bad).is_err());
    bad.payload = "x".repeat(1_048_577);
    assert!(matches!(
        ExperienceDynamics::restore(InstallationId(5), &bad),
        Err(ExperienceError::OversizedCheckpoint)
    ));
    assert!(ExperienceCheckpoint::from_bytes(&serde_json::to_vec(&bad).unwrap()).is_err());
    let mut payload: serde_json::Value = serde_json::from_str(&saved.payload).unwrap();
    let duplicate = payload["cells"][0].clone();
    payload["cells"].as_array_mut().unwrap().push(duplicate);
    bad.payload = serde_json::to_string(&payload).unwrap();
    assert!(ExperienceDynamics::restore(InstallationId(5), &bad).is_err());
    payload["cells"] = serde_json::json!([]);
    payload["descriptors"] = serde_json::json!(vec![descriptor(100); 65]);
    bad.payload = serde_json::to_string(&payload).unwrap();
    assert!(ExperienceDynamics::restore(InstallationId(5), &bad).is_err());
}

#[test]
fn full_cell_capacity_round_trips_without_unbounded_growth() {
    let mut model = model();
    for id in 101..132 {
        model.register(descriptor(id)).unwrap();
    }
    for seq in 1..=40 {
        let mut input = frame(seq, seq * 250_000_000, 0.2);
        input.context.foreground = seq;
        for id in 101..132 {
            let mut value = input.values[0];
            value.id = ExperienceSignalId(id);
            input.values.push(value);
        }
        model.ingest(&input, identity()).unwrap();
    }
    assert_eq!(model.status().cells, 1024);
    assert_eq!(model.status().cells_updated, 1280);
    let checkpoint_started = std::time::Instant::now();
    let saved = model.checkpoint().unwrap();
    let checkpoint_us = checkpoint_started.elapsed().as_micros();
    assert!(saved.payload.len() <= 1_048_576);
    let restore_started = std::time::Instant::now();
    let restored = ExperienceDynamics::restore(InstallationId(5), &saved).unwrap();
    let restore_us = restore_started.elapsed().as_micros();
    eprintln!(
        "experience full-capacity cells=1024 payload_bytes={} checkpoint_us={} restore_us={}",
        saved.payload.len(),
        checkpoint_us,
        restore_us
    );
    assert_eq!(restored.status().cells, 1024);
}

#[test]
fn medallion_worldmodel_and_core_share_one_optional_advisory_projection() {
    use apollo_engine::engine::{
        capability_graph::CapabilityGraph,
        rsi::GenerationId,
        telemetry_medallion::{HardwareRegime, TelemetryMedallion},
        unified_cognitive_state::{ExperienceProjection, UnifiedState, UnifiedStateInputs},
        world_model::WorldModel,
        world_state::{FeatureStore, WorldStateSnapshot},
    };
    let mut owner = TelemetryMedallion::new(InstallationId(5));
    owner.bind_live_hardware(HardwareRegime {
        p_core_count: 4,
        e_core_count: 4,
        ram_gib: 16,
    });
    owner.register_experience_signal(descriptor(100)).unwrap();
    let input = frame(1, 1_000_000_000, 0.4);
    owner.observe_experience(&input, identity()).unwrap();
    let before = owner.metrics();
    assert_eq!(before.experience_dynamics.frames, 1);
    assert_eq!(before.actuator_issued_total, 0);
    assert_eq!(before.gold_total, 0);
    let mut world_model = WorldModel::default();
    world_model.attach_context(owner.trusted_view());
    let experience = world_model
        .experience_snapshot(identity(), input.received_at_ns)
        .unwrap();
    let world =
        WorldStateSnapshot::new(identity(), 0, FeatureStore::try_new(1, vec![0.2]).unwrap())
            .unwrap();
    let capabilities = CapabilityGraph::try_new(7, "simulated", vec![]).unwrap();
    let state = UnifiedState::encode(
        &world,
        &capabilities,
        UnifiedStateInputs {
            generation: GenerationId(1),
            experience: Some(ExperienceProjection {
                snapshot: experience,
                now_ns: input.received_at_ns,
            }),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(state.experience().is_some());
    let stale = UnifiedState::encode(
        &world,
        &capabilities,
        UnifiedStateInputs {
            generation: GenerationId(1),
            experience: Some(ExperienceProjection {
                snapshot: experience,
                now_ns: input.received_at_ns + 11_000_000_000,
            }),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(
        stale.experience().is_none(),
        "optional staleness must never make the whole Core abstain"
    );
    owner.invalidate_experience();
    world_model.attach_context(owner.trusted_view());
    assert!(world_model
        .experience_snapshot(identity(), input.received_at_ns)
        .is_none());
    let saved = owner.snapshot();
    let mut restored = TelemetryMedallion::new(InstallationId(5));
    restored.restore(saved);
    assert_eq!(restored.metrics().experience_dynamics.cells, 1);
    assert!(restored.metrics().experience_snapshot.is_none());
}

#[test]
fn future_experience_checkpoint_is_quarantined_without_erasing_other_medallions() {
    use apollo_engine::engine::telemetry_medallion::{
        TelemetryMedallion, TelemetryMedallionPersisted,
    };
    let mut owner = TelemetryMedallion::new(InstallationId(5));
    let mut saved = owner.snapshot();
    saved.bronze_total = 19;
    let future = ExperienceCheckpoint {
        schema_version: 2,
        payload: "{\"future\":true}".into(),
    };
    saved.experience_dynamics = Some(future.clone());
    let bytes = serde_json::to_vec(&saved).unwrap();
    owner.restore(serde_json::from_slice::<TelemetryMedallionPersisted>(&bytes).unwrap());
    assert_eq!(owner.metrics().bronze_total, 19);
    assert!(owner.metrics().experience_dynamics.restore_quarantined);
    let quarantined = owner.snapshot().experience_dynamics.unwrap();
    assert_eq!(quarantined.schema_version, future.schema_version);
    assert_eq!(quarantined.payload, "quarantined-untrusted-experience");
    assert_ne!(quarantined.payload, future.payload);
    let old: TelemetryMedallionPersisted = serde_json::from_str("{}").unwrap();
    owner.restore(old);
    assert_eq!(owner.metrics().experience_dynamics.cells, 0);
    assert!(!owner.metrics().experience_dynamics.restore_quarantined);
}

#[test]
fn rejected_experience_payload_never_repersists_untrusted_app_content() {
    use apollo_engine::engine::telemetry_medallion::TelemetryMedallion;
    let private_marker = "https://private.example.invalid/secret-app-title";
    let mut owner = TelemetryMedallion::new(InstallationId(5));
    let mut saved = owner.snapshot();
    saved.experience_dynamics = Some(ExperienceCheckpoint {
        schema_version: 9,
        payload: format!("{{\"page\":\"{private_marker}\"}}"),
    });
    owner.restore(saved);
    assert!(owner.metrics().experience_dynamics.restore_quarantined);
    let persisted = serde_json::to_string(&owner.snapshot()).unwrap();
    assert!(!persisted.contains(private_marker));
    assert!(persisted.contains("quarantined-untrusted-experience"));
}

#[test]
fn missing_dimensions_stay_missing_and_a_schema_update_only_invalidates_its_signal() {
    let mut model = model();
    model.register(descriptor(101)).unwrap();
    let mut input = frame(1, 250_000_000, 0.2);
    let mut extra = input.values[0];
    extra.id = ExperienceSignalId(101);
    extra.value = 0.7;
    input.values.push(extra);
    model.ingest(&input, identity()).unwrap();
    input.values.pop();
    input.sequence += 1;
    input.observed_at_ns += 250_000_000;
    input.received_at_ns = input.observed_at_ns;
    model.ingest(&input, identity()).unwrap();
    let snapshot = model
        .snapshot(identity(), input.context, input.received_at_ns)
        .unwrap();
    let absent = snapshot
        .signals
        .into_iter()
        .flatten()
        .find(|s| s.id == extra.id)
        .unwrap();
    assert_eq!(absent.current, 0.7);
    assert_eq!(absent.scales[0].unwrap().live_samples, 1);
    assert_eq!(absent.observed_at_ns, 250_000_000);
    let mut changed = descriptor(100);
    changed.version = 2;
    model.register(changed).unwrap();
    assert_eq!(model.status().cells, 1);
    assert_eq!(
        model
            .snapshot(identity(), input.context, input.received_at_ns)
            .unwrap()
            .signals
            .iter()
            .flatten()
            .next()
            .unwrap()
            .id,
        extra.id
    );
}

#[test]
fn recent_changes_adapt_faster_than_long_term_normality() {
    let mut model = model();
    for seq in 1..=32 {
        model
            .ingest(&frame(seq, seq * 250_000_000, 0.2), identity())
            .unwrap();
    }
    for seq in 33..=64 {
        model
            .ingest(&frame(seq, seq * 250_000_000, 0.8), identity())
            .unwrap();
    }
    let final_frame = frame(64, 64 * 250_000_000, 0.8);
    let value = summary(&model, &final_frame);
    let means = value.scales.map(|s| s.unwrap().mean);
    assert!(means[0] > 0.79);
    assert!(means[0] > means[1] && means[1] > means[2]);
    assert!(means[2] < 0.25);
}

#[test]
fn source_and_surface_contexts_never_share_baselines() {
    let mut model = model();
    let a = frame(1, 250_000_000, 0.1);
    model.ingest(&a, identity()).unwrap();
    let mut b = a.clone();
    b.context.source = [2; 16];
    b.values[0].value = 0.8;
    model.ingest(&b, identity()).unwrap();
    let mut c = b.clone();
    c.context.surface = Some([3; 16]);
    c.values[0].value = 0.5;
    model.ingest(&c, identity()).unwrap();
    assert_eq!(summary(&model, &a).current, 0.1);
    assert_eq!(summary(&model, &b).current, 0.8);
    assert_eq!(summary(&model, &c).current, 0.5);
    assert_eq!(model.status().cohorts, 3);
}

#[test]
fn exhausted_generation_refuses_a_frame_without_consuming_it() {
    let mut model = model();
    model
        .ingest(&frame(1, 250_000_000, 0.2), identity())
        .unwrap();
    let mut saved = model.checkpoint().unwrap();
    let mut payload: serde_json::Value = serde_json::from_str(&saved.payload).unwrap();
    payload["access"] = serde_json::json!(u64::MAX);
    saved.payload = serde_json::to_string(&payload).unwrap();
    let mut restored = ExperienceDynamics::restore(InstallationId(5), &saved).unwrap();
    assert_eq!(
        restored.ingest(&frame(2, 500_000_000, 0.4), identity()),
        Err(ExperienceError::Exhausted)
    );
    assert_eq!(restored.status().cells_updated, 0);
}

#[test]
fn a_slow_update_cannot_refresh_expired_fast_statistics() {
    let mut model = model();
    for seq in 1..=8 {
        model
            .ingest(&frame(seq, seq * 250_000_000, 0.2), identity())
            .unwrap();
    }
    let mut slow = frame(9, 20_000_000_000, 0.8);
    slow.values[0].aggregation_ns = 8_000_000_000;
    model.ingest(&slow, identity()).unwrap();
    let value = summary(&model, &slow);
    assert!(value.scales[0].is_none());
    assert!(value.scales[1].is_none());
    assert_eq!(value.scales[2].unwrap().live_samples, 1);
}

#[test]
fn new_source_epochs_revalidate_the_prior_without_counting_old_live_support() {
    let mut model = model();
    model.register(descriptor(101)).unwrap();
    let mut previous = frame(1, 1, 0.7);
    previous.values[0].id = ExperienceSignalId(101);
    model.ingest(&previous, identity()).unwrap();
    for seq in 2..=9 {
        model
            .ingest(&frame(seq, seq * 250_000_000, 0.2), identity())
            .unwrap();
    }
    let mut next = frame(1, 3_000_000_000, 0.8);
    next.source_epoch = 2;
    model.ingest(&next, identity()).unwrap();
    assert_eq!(summary(&model, &next).scales[0].unwrap().live_samples, 1);
    assert_eq!(
        model
            .snapshot(identity(), next.context, next.received_at_ns)
            .unwrap()
            .signals
            .iter()
            .flatten()
            .count(),
        1
    );
}

#[test]
fn combined_snapshots_expire_at_the_oldest_contributing_revision() {
    let mut model = model();
    model.register(descriptor(101)).unwrap();
    model
        .ingest(&frame(1, 1_000_000_000, 0.2), identity())
        .unwrap();
    let mut next = frame(2, 2_000_000_000, 0.8);
    next.identity.revision = 6;
    next.values[0].id = ExperienceSignalId(101);
    model.ingest(&next, next.identity).unwrap();
    let snapshot = model
        .snapshot(next.identity, next.context, next.received_at_ns)
        .unwrap();
    assert_eq!(snapshot.signals.iter().flatten().count(), 2);
    let mut later = next.identity;
    later.revision = 8;
    assert!(!snapshot.valid_for(later, next.received_at_ns));
}

#[test]
fn capacity_eviction_protects_every_existing_cell_in_the_incoming_frame() {
    let mut model = model();
    for id in 101..133 {
        model.register(descriptor(id)).unwrap();
    }
    for seq in 1..=32 {
        let mut input = frame(seq, seq * 250_000_000, 0.2);
        input.context.foreground = seq;
        for id in 101..132 {
            let mut value = input.values[0];
            value.id = ExperienceSignalId(id);
            input.values.push(value);
        }
        model.ingest(&input, identity()).unwrap();
    }
    let mut incoming = frame(33, 33 * 250_000_000, 0.9);
    incoming.context.foreground = 1;
    let old = incoming.values[0];
    incoming.values[0].id = ExperienceSignalId(132);
    incoming.values.push(old);
    model.ingest(&incoming, identity()).unwrap();
    assert_eq!(
        summary(&model, &incoming).scales[2].unwrap().live_samples,
        2
    );
    assert_eq!(model.status().cells_evicted, 1);
}

#[test]
fn malformed_optional_envelopes_never_break_unrelated_medallion_restore() {
    use apollo_engine::engine::telemetry_medallion::TelemetryMedallionPersisted;
    for invalid in [
        serde_json::json!({"schema_version":1,"payload":33}),
        serde_json::json!({"schema_version":1,"payload":"x".repeat(1_048_577)}),
        serde_json::json!([1, 2, 3]),
    ] {
        let state = serde_json::json!({"bronze_total":19,"experience_dynamics":invalid});
        let decoded: TelemetryMedallionPersisted =
            serde_json::from_value(state).expect("optional experience corruption must be isolated");
        assert_eq!(decoded.bronze_total, 19);
    }
}

#[test]
fn scope_reset_is_lazy_and_ingestion_work_tracks_input_width() {
    for width in [1, 8, 32] {
        for events in [32u64, 256, 2048] {
            let mut model = model();
            for id in 101..100 + width {
                model.register(descriptor(id)).unwrap();
            }
            let started = std::time::Instant::now();
            for seq in 1..=events {
                let mut input = frame(seq, seq * 250_000_000, 0.2);
                input.context.foreground = seq % 64 + 1;
                // Even a session boundary must not sweep all retained cells.
                input.identity.session_revision = seq;
                for id in 101..100 + width {
                    let mut value = input.values[0];
                    value.id = ExperienceSignalId(id);
                    input.values.push(value);
                }
                model.ingest(&input, input.identity).unwrap();
            }
            let status = model.status();
            eprintln!(
                "experience events={events} width={width} examined={} updated={} elapsed_us={}",
                status.cells_examined,
                status.cells_updated,
                started.elapsed().as_micros()
            );
            assert_eq!(status.cells_updated, events * u64::from(width));
            // Includes validation and bounded LRU searches; no history-size multiplier.
            assert!(status.cells_examined <= events * u64::from(width) * 3);
            assert!(status.cells <= 1024 && status.cohorts <= 64);
        }
    }
    let source = include_str!("../src/engine/experience_dynamics/memory.rs");
    let invalidate = source
        .split_once("pub fn invalidate_live(&mut self)")
        .unwrap()
        .1
        .split_once("pub fn snapshot")
        .unwrap()
        .0;
    assert!(
        !invalidate.contains("self.cells"),
        "scope invalidation must use the generation index, not walk retained cells"
    );
}

#[test]
fn registry_expands_without_reinterpreting_a_registered_unit() {
    let mut registry = ExperienceRegistry::default();
    assert_eq!(
        registry.register(descriptor(100)),
        Ok(RegistryChange::Inserted)
    );
    assert_eq!(
        registry.register(descriptor(100)),
        Ok(RegistryChange::Unchanged)
    );
    let mut changed = descriptor(100);
    changed.unit = ExperienceUnit::Milliseconds;
    assert_eq!(
        registry.register(changed),
        Err(ExperienceError::IncompatibleDescriptor)
    );
    assert_eq!(registry.len(), 1);
    assert_eq!(
        registry.get(ExperienceSignalId(100)).unwrap().unit,
        ExperienceUnit::Fraction
    );
}

#[test]
fn per_value_observation_time_is_validated_before_consuming_the_frame() {
    let mut model = model();
    model.register(descriptor(101)).unwrap();
    let mut input = frame(1, 10_000_000_000, 0.2);
    input.values[0].observed_at_ns = Some(9_000_000_000);
    let mut extra = input.values[0];
    extra.id = ExperienceSignalId(101);
    extra.observed_at_ns = Some(11_000_000_000);
    input.values.push(extra);
    assert_eq!(
        model.ingest(&input, identity()),
        Err(ExperienceError::InvalidFrame)
    );
    assert_eq!(model.status().cells_updated, 0);
    input.values[1].observed_at_ns = Some(8_000_000_000);
    model.ingest(&input, identity()).unwrap();
    assert_eq!(summary(&model, &input).observed_at_ns, 9_000_000_000);
    input.values.pop();
    input.sequence = 2;
    input.observed_at_ns += 1_000_000_000;
    input.received_at_ns = input.observed_at_ns;
    input.values[0].observed_at_ns = Some(8_000_000_000);
    assert_eq!(
        model.ingest(&input, identity()),
        Err(ExperienceError::NonForwardTime)
    );
    input.values[0].observed_at_ns = Some(10_000_000_000);
    model.ingest(&input, identity()).unwrap();
    assert_eq!(summary(&model, &input).observed_at_ns, 10_000_000_000);
    let mut legacy = serde_json::to_value(input.values[0]).unwrap();
    legacy.as_object_mut().unwrap().remove("observed_at_ns");
    let legacy: ExperienceValue = serde_json::from_value(legacy).unwrap();
    assert_eq!(legacy.observed_at_ns, None);
}

#[test]
fn restored_and_invalidated_scales_never_reuse_a_prediction_reference() {
    let mut model = model();
    for seq in 1..=9 {
        model
            .ingest(&frame(seq, seq * 250_000_000, 0.2), identity())
            .unwrap();
    }
    let last = frame(9, 9 * 250_000_000, 0.2);
    assert_eq!(
        summary(&model, &last).scales[1]
            .unwrap()
            .reference
            .unwrap()
            .live_samples,
        8
    );
    let saved = model.checkpoint().unwrap();
    let mut restored = ExperienceDynamics::restore(InstallationId(5), &saved).unwrap();
    let mut next = frame(10, 10 * 250_000_000, 0.8);
    next.identity.daemon_epoch += 1;
    restored.ingest(&next, next.identity).unwrap();
    assert!(summary(&restored, &next).scales[1]
        .unwrap()
        .reference
        .is_none());
    restored.invalidate_live();
    next.sequence += 1;
    next.observed_at_ns += 250_000_000;
    next.received_at_ns = next.observed_at_ns;
    restored.ingest(&next, next.identity).unwrap();
    assert!(summary(&restored, &next).scales[1]
        .unwrap()
        .reference
        .is_none());
}

#[test]
fn a_coarse_update_cannot_reuse_a_fine_scales_previous_prediction_reference() {
    let mut model = model();
    for seq in 1..=9 {
        model
            .ingest(&frame(seq, seq * 250_000_000, 0.2), identity())
            .unwrap();
    }
    let mut coarse = frame(10, 12_000_000_000, 0.8);
    coarse.values[0].aggregation_ns = 8_000_000_000;
    model.ingest(&coarse, identity()).unwrap();
    let value = summary(&model, &coarse);
    assert!(
        value.scales[1].unwrap().reference.is_none(),
        "an old fine-scale reference does not belong to this coarse observation"
    );
    assert!(value.scales[2].unwrap().reference.is_some());
}

#[test]
fn integrity_review_populated_references_fit_the_checkpoint_and_remain_transient() {
    let mut model = model();
    for id in 101..132 {
        model.register(descriptor(id)).unwrap();
    }
    let mut sequence = 0;
    for lap in 1..=16 {
        for cohort in 0..32 {
            sequence += 1;
            let mut input = frame(sequence, lap * 1_000_000_000 + cohort * 1_000_000 + 1, 0.2);
            input.context.foreground = cohort + 1;
            input.quality = 0.9876543210987654;
            input.values.clear();
            for id in 100..132 {
                input.values.push(ExperienceValue {
                    observed_at_ns: None,
                    id: ExperienceSignalId(id),
                    version: 1,
                    unit: ExperienceUnit::Fraction,
                    precision: ExperiencePrecision::Sampled,
                    value: ((sequence * 1543 + u64::from(id) * 881) % 9973) as f64 / 9973.0,
                    aggregation_ns: 1_000_000,
                    clock_error_ns: 1000,
                });
            }
            model.ingest(&input, identity()).unwrap();
        }
    }
    assert_eq!(model.status().cells, 1024);
    let saved = model
        .checkpoint()
        .expect("a fully learned bounded model must remain persistable");
    assert!(saved.payload.len() <= 1_048_576);
    assert!(
        !saved.payload.contains("\"reference\""),
        "a pre-observation reference is runtime-only, not durable authority"
    );
    assert_eq!(
        ExperienceDynamics::restore(InstallationId(5), &saved)
            .unwrap()
            .status()
            .cells,
        1024
    );
}

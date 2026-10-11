//! Off-hot-path JEPA tick. Continuity parks *forecast attach*, not the
//! observational encoder. The tick never actuates.

#![allow(clippy::too_many_arguments)]

use apollo_engine::engine::assistant_api::CognitiveCore;
use apollo_engine::engine::jepa::{JepaObservation, JepaStatus};
use apollo_engine::engine::types::RuntimeMetrics;
use apollo_engine::engine::world_model::WorldModel;

pub fn observation_from_metrics(
    metrics: &RuntimeMetrics,
    capability_revision: u64,
    cycle: u64,
    unix_ms: u64,
    last_intervention: f64,
    scars: f64,
) -> JepaObservation {
    let p95 = if metrics.p95_cycle_ms.is_finite() {
        (metrics.p95_cycle_ms / 200.0).clamp(0.0, 1.0)
    } else {
        0.0
    };
    JepaObservation {
        cycle,
        unix_ms,
        cpu: metrics.cpu_mean_busy.clamp(0.0, 1.0),
        gpu: metrics
            .gpu_imagination_last_positive_probability
            .clamp(0.0, 1.0),
        memory: metrics.memory_pressure.clamp(0.0, 1.0),
        swap: if metrics.swap_total_bytes == 0 {
            0.0
        } else {
            (metrics.swap_used_bytes as f64 / metrics.swap_total_bytes as f64).clamp(0.0, 1.0)
        },
        pressure: metrics.si_pressure_smooth.clamp(0.0, 1.0),
        thermal: if metrics.thermal_level == "nominal" {
            0.0
        } else {
            0.6
        },
        latency: p95,
        p95,
        qos: (1.0 - (metrics.interaction_qos_reverts.min(10) as f64 / 10.0)).clamp(0.0, 1.0),
        stutter: metrics.thrashing_score.clamp(0.0, 1.0),
        regime: metrics.si_pressure_smooth.clamp(0.0, 1.0),
        foreground: if metrics.user_idle_secs < 5.0 {
            1.0
        } else {
            0.0
        },
        capability: ((capability_revision % 1000) as f64) / 1000.0,
        last_intervention,
        scars: scars.clamp(0.0, 1.0),
        temporal: ((cycle % 8) as f64) / 8.0,
    }
}

pub fn tick(
    core: &mut CognitiveCore,
    metrics: &RuntimeMetrics,
    world_model: &mut WorldModel,
    capability_revision: u64,
    cycle: u64,
    unix_ms: u64,
    optional_work_allowed: bool,
    janelia_available: bool,
    world_model_ready: bool,
    candidates: &[&str],
    last_intervention: f64,
    scars: f64,
) -> JepaStatus {
    let observation = observation_from_metrics(
        metrics,
        capability_revision,
        cycle,
        unix_ms,
        last_intervention,
        scars,
    );
    let status = core.tick(
        observation,
        candidates,
        world_model_ready,
        janelia_available,
        optional_work_allowed,
    );
    if optional_work_allowed {
        if let Some(forecast) = core.forecast(candidates) {
            world_model.set_runtime_cycle(cycle);
            world_model.attach_jepa_forecast(forecast);
        }
    }
    status
}

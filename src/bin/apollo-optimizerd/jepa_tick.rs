//! Off-hot-path JEPA tick. Continuity parks *forecast attach*, not the
//! observational encoder. The tick never actuates.

#![allow(clippy::too_many_arguments)]

use apollo_engine::engine::assistant_api::CognitiveCore;
use apollo_engine::engine::background_collectors::{PressureData, RESPONSIVE_PRESSURE_MAX_AGE};
use apollo_engine::engine::decision_ledger::{
    ActuatorDecisionOutcome as Outcome, CycleDecisionEvents,
};
use apollo_engine::engine::jepa::{JepaObservation, JepaStatus};
use apollo_engine::engine::types::RuntimeMetrics;
use apollo_engine::engine::world_model::WorldModel;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CycleScope {
    pub cycle: u64,
    pub epoch: u64,
    pub revision: u64,
    pub generation: u64,
}

impl CycleScope {
    pub fn follows(self, previous: Self) -> bool {
        previous.cycle.checked_add(1) == Some(self.cycle)
            && self.epoch == previous.epoch
            && self.revision == previous.revision
            && self.generation == previous.generation
    }
}

/// A local change is context, not causal credit. Missing terminal receipts
/// cannot be treated as a verified cycle with no intervention.
pub fn intervention(cycle: u64, events: &CycleDecisionEvents) -> Option<bool> {
    if events.dropped_total() != 0 {
        return None;
    }
    let mut known = true;
    for event in events.as_slice() {
        match event.outcome {
            Outcome::Applied | Outcome::Reverted => {
                if event.observed_cycle == cycle && event.attribution.grants_local_authority() {
                    return Some(true);
                }
                known = false;
            }
            Outcome::Pending | Outcome::Failed => known = false,
            Outcome::Blocked
            | Outcome::NoOp
            | Outcome::Rejected
            | Outcome::Vetoed
            | Outcome::Expired => {}
        }
    }
    known.then_some(false)
}

#[derive(Clone, Copy)]
pub struct RsiSignal {
    pub scope: CycleScope,
    pub residual: f64,
    pub novelty: f64,
    pub ood: bool,
}

impl RsiSignal {
    pub fn from_tick(scope: CycleScope, status: &JepaStatus) -> Option<Self> {
        let ready =
            status.verdict == "ready" && !status.ood && status.last_success_cycle == scope.cycle;
        let ood = status.verdict == "ood" && status.ood;
        (status.generation == scope.generation && (ready || ood)).then_some(Self {
            scope,
            residual: status.residual_ema,
            novelty: status.novelty,
            ood,
        })
    }
}

fn normalized(value: f64, scale: f64) -> f64 {
    if value.is_finite() && value >= 0.0 {
        (value / scale).clamp(0.0, 1.0)
    } else {
        f64::NAN
    }
}

pub fn observation_from_metrics(
    metrics: &RuntimeMetrics,
    capability_revision: u64,
    cycle: u64,
    unix_ms: u64,
    last_intervention: f64,
    scars: f64,
) -> JepaObservation {
    let p95 = normalized(metrics.p95_cycle_ms, 200.0);
    JepaObservation {
        cycle,
        unix_ms,
        cpu: normalized(metrics.cpu_mean_busy, 1.0),
        gpu: metrics
            .gpu_active_residency
            .and_then(|sample| sample.fraction())
            .unwrap_or(f64::NAN),
        memory: if metrics.memory_pressure_sample_fresh {
            normalized(metrics.memory_pressure, 1.0)
        } else {
            f64::NAN
        },
        swap: if metrics.swap_total_bytes == 0 {
            f64::NAN
        } else {
            (metrics.swap_used_bytes as f64 / metrics.swap_total_bytes as f64).clamp(0.0, 1.0)
        },
        pressure: normalized(metrics.si_pressure_smooth, 1.0),
        thermal: match metrics.thermal_level.as_str() {
            "nominal" | "normal" => 0.0,
            "moderate" | "fair" | "elevated" => 0.33,
            "high" | "serious" => 0.67,
            "critical" => 1.0,
            _ => f64::NAN,
        },
        latency: metrics
            .user_interaction_p95_ms
            .filter(|value| value.is_finite() && *value >= 0.0)
            .map(|value| (value / 1000.0).clamp(0.0, 1.0))
            .unwrap_or(f64::NAN),
        p95,
        qos: f64::from(metrics.interaction_qos_active),
        // VmRate reports weighted events/s, not a probability. Match the
        // UnifiedState and causal-dynamics input scale.
        stutter: normalized(metrics.thrashing_score, 50_000.0),
        regime: normalized(metrics.si_pressure_smooth, 1.0),
        foreground: if metrics.user_idle_secs < 5.0 {
            1.0
        } else {
            0.0
        },
        capability: ((capability_revision % 1000) as f64) / 1000.0,
        last_intervention,
        scars: normalized(scars, 1.0),
        temporal: ((cycle % 8) as f64) / 8.0,
    }
}

#[derive(Clone, Copy)]
pub struct TickInput {
    pub observation: JepaObservation,
    missing: &'static str,
}

impl TickInput {
    /// Use the very same acquisition as Sense, not values copied into
    /// RuntimeMetrics at the end of the previous daemon cycle.
    pub fn with_sense(
        mut self,
        sample: &PressureData,
        last_vm: Option<Instant>,
        resumed: Option<Instant>,
        now: Instant,
    ) -> Self {
        let fresh = |at: Instant, limit: Duration| {
            resumed.is_none_or(|floor| at > floor)
                && now
                    .checked_duration_since(at)
                    .is_some_and(|age| age <= limit)
        };
        if !self.observation.memory.is_finite()
            || !sample.physical_vm_sample_at().is_some_and(|at| {
                last_vm.is_none_or(|previous| at > previous)
                    && fresh(at, RESPONSIVE_PRESSURE_MAX_AGE)
            })
        {
            self.observation.memory = f64::NAN;
            self.missing = "pressure-stale-or-repeated";
        } else if !sample
            .physical_cpu_sample_at()
            .is_some_and(|at| fresh(at, Duration::from_secs(3)))
            || !(0.0..=1.0).contains(&sample.cpu_saturation.mean_busy)
        {
            self.observation.cpu = f64::NAN;
            self.missing = "cpu-stale";
        } else if !sample.swap_sample_valid
            || sample.swap_total_bytes == 0
            || sample.swap_used_bytes > sample.swap_total_bytes
        {
            self.observation.swap = f64::NAN;
            self.missing = "swap-unavailable";
        } else {
            self.observation.memory = sample.memory_pressure;
            self.observation.cpu = normalized(sample.cpu_saturation.mean_busy, 1.0);
            self.observation.stutter = normalized(sample.thrashing_score, 50_000.0);
            self.observation.swap = normalized(
                sample.swap_used_bytes as f64,
                sample.swap_total_bytes as f64,
            );
        }
        self
    }
}

pub fn prepare(
    metrics: &RuntimeMetrics,
    capability_revision: u64,
    cycle: u64,
    unix_ms: u64,
    last_intervention: f64,
    scars: f64,
) -> TickInput {
    let observation = observation_from_metrics(
        metrics,
        capability_revision,
        cycle,
        unix_ms,
        last_intervention,
        scars,
    );
    let missing = if !last_intervention.is_finite() {
        "receipt-window-unavailable"
    } else if !metrics.memory_pressure_sample_fresh {
        "pressure-stale"
    } else if metrics.swap_total_bytes == 0 {
        "swap-unavailable"
    } else if !observation.gpu.is_finite() {
        "gpu-observation-unavailable"
    } else if metrics.user_interaction_p95_ms.is_none() {
        "user-latency-unavailable"
    } else {
        "input-unavailable"
    };
    TickInput {
        observation,
        missing,
    }
}

#[cfg(test)]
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
    tick_prepared(
        core,
        prepare(
            metrics,
            capability_revision,
            cycle,
            unix_ms,
            last_intervention,
            scars,
        ),
        world_model,
        optional_work_allowed,
        janelia_available,
        world_model_ready,
        candidates,
    )
}

pub fn tick_prepared(
    core: &mut CognitiveCore,
    input: TickInput,
    world_model: &mut WorldModel,
    optional_work_allowed: bool,
    janelia_available: bool,
    world_model_ready: bool,
    candidates: &[&str],
) -> JepaStatus {
    let observation = input.observation;
    let cycle = observation.cycle;
    if !observation.is_finite() {
        core.censor_observation_gap();
        world_model.clear_jepa_forecast();
        let mut status = core.jepa.status();
        status.verdict = "abstain".to_string();
        status.intent_abstain = true;
        status.abstain_reason = input.missing.to_string();
        status.last_insight = format!("JEPA source withheld: {}", status.abstain_reason);
        return status;
    }
    let status = core.tick(
        observation,
        candidates,
        world_model_ready,
        janelia_available,
        optional_work_allowed,
    );
    let forecast = (optional_work_allowed && status.verdict == "ready" && !status.ood)
        .then(|| core.current_forecast(cycle).cloned())
        .flatten()
        .filter(|forecast| forecast.cycle == cycle && forecast.observational.verdict.is_usable());
    if let Some(forecast) = forecast {
        world_model.set_runtime_cycle(cycle);
        world_model.attach_jepa_forecast(forecast);
    } else {
        world_model.clear_jepa_forecast();
    }
    status
}

#[cfg(test)]
mod tests {
    use super::*;
    use apollo_engine::engine::ioreport::{GpuActiveResidency, GpuResidencySource};

    fn measured_metrics() -> RuntimeMetrics {
        RuntimeMetrics {
            memory_pressure_sample_fresh: true,
            memory_pressure: 0.3,
            swap_total_bytes: 1024,
            swap_used_bytes: 0,
            ioreport_available: true,
            ioreport_gpu_pct: 0.25,
            gpu_active_residency: GpuActiveResidency::from_sample(
                0.25,
                GpuResidencySource::IoReport,
                Duration::ZERO,
            ),
            user_interaction_p95_ms: Some(50.0),
            p95_cycle_ms: 40.0,
            thermal_level: "nominal".into(),
            ..RuntimeMetrics::default()
        }
    }

    #[test]
    fn sense_requires_a_new_vm_and_independently_fresh_cpu_after_wake() {
        let now = Instant::now();
        let before = now - Duration::from_millis(200);
        let mut sample = PressureData {
            generation: 1,
            cpu_generation: 2,
            vm_sample_valid: true,
            memory_pressure: 0.42,
            thrashing_score: 3000.0,
            vm_sampled_at: Some(now),
            cpu_sampled_at: Some(now),
            updated_at: now,
            swap_sample_valid: true,
            swap_total_bytes: 1024,
            swap_used_bytes: 512,
            ..Default::default()
        };
        sample.cpu_saturation.per_core_busy = vec![0.6];
        sample.cpu_saturation.mean_busy = 0.6;
        let input = prepare(&measured_metrics(), 1, 20, 1234, 0.0, 0.0);
        let obs = input
            .with_sense(&sample, None, Some(before), now)
            .observation;
        assert!(obs.is_finite());
        assert_eq!(
            (obs.cpu, obs.memory, obs.stutter, obs.swap),
            (0.6, 0.42, 0.06, 0.5)
        );
        assert!(!input
            .with_sense(&sample, Some(now), None, now)
            .observation
            .is_finite());
        sample.cpu_sampled_at = Some(before);
        assert!(!input
            .with_sense(&sample, None, Some(before), now)
            .observation
            .is_finite());
        sample.cpu_sampled_at = Some(now);
        sample.vm_sampled_at = Some(before);
        assert!(!input
            .with_sense(&sample, None, Some(before), now)
            .observation
            .is_finite());
    }

    #[test]
    fn one_cycle_context_never_crosses_wake_revision_or_mutation() {
        let old = CycleScope {
            cycle: 10,
            epoch: 1,
            revision: 2,
            generation: 3,
        };
        let next = CycleScope { cycle: 11, ..old };
        assert!(next.follows(old));
        for stale in [
            CycleScope { cycle: 8, ..old },
            CycleScope { epoch: 0, ..old },
            CycleScope { revision: 1, ..old },
            CycleScope {
                generation: 2,
                ..old
            },
        ] {
            assert!(!next.follows(stale));
        }
        let mut status = JepaStatus {
            generation: 3,
            last_success_cycle: 10,
            verdict: "parked".into(),
            ..Default::default()
        };
        assert!(RsiSignal::from_tick(old, &status).is_none());
        status.verdict = "ready".into();
        assert!(RsiSignal::from_tick(old, &status).is_some());
        assert!(RsiSignal::from_tick(next, &status).is_none());
    }

    #[test]
    fn intervention_tracks_one_local_receipt_batch_not_lifetime_counters() {
        use apollo_engine::engine::decision_ledger::ActuatorDecisionEvent as Event;
        for (outcome, expected) in [
            (Outcome::Applied, Some(true)),
            (Outcome::Reverted, Some(true)),
            (Outcome::NoOp, Some(false)),
            (Outcome::Pending, None),
            (Outcome::Failed, None),
        ] {
            let mut events = CycleDecisionEvents::default();
            events.push(Event::local(
                "io:background",
                "test",
                12,
                outcome,
                "test",
                "",
            ));
            assert_eq!(intervention(12, &events), expected);
        }
        let mut events = CycleDecisionEvents::default();
        assert_eq!(intervention(13, &events), Some(false));
        events.push(Event::imported("boost", "test", 13, Outcome::Applied, ""));
        assert_eq!(intervention(13, &events), None);
    }

    #[test]
    fn integrity_jepa_uses_physical_gpu_user_latency_and_live_qos_state() {
        let mut metrics = measured_metrics();
        metrics.gpu_imagination_last_positive_probability = 0.99;
        metrics.interaction_qos_reverts = 500;
        metrics.thrashing_score = 5_000.0;
        let observation = observation_from_metrics(&metrics, 1, 1, 1000, 0.0, 0.0);
        assert_eq!(observation.stutter, 0.1);
        assert_eq!(observation.gpu, 0.25);
        assert_eq!(observation.latency, 0.05);
        assert_eq!(observation.qos, 0.0);
        assert_eq!(observation.p95, 0.2);
        assert!(observation.is_finite());
    }

    #[test]
    fn integrity_jepa_accepts_measured_idle_from_powermetrics_without_ioreport() {
        let mut metrics = measured_metrics();
        metrics.ioreport_available = false;
        metrics.gpu_active_residency = GpuActiveResidency::from_sample(
            0.0,
            GpuResidencySource::Powermetrics,
            Duration::from_secs(8),
        );
        let observation = observation_from_metrics(&metrics, 1, 1, 1000, 0.0, 0.0);
        assert_eq!(observation.gpu, 0.0);
        assert!(observation.is_finite());

        let encoded = serde_json::to_value(&metrics).unwrap();
        let mut legacy = encoded.clone();
        legacy
            .as_object_mut()
            .unwrap()
            .remove("gpu_active_residency");
        let legacy: RuntimeMetrics = serde_json::from_value(legacy).unwrap();
        assert!(legacy.gpu_active_residency.is_none());

        for invalid in [
            serde_json::json!({"fraction": 25.0, "source": "powermetrics", "age_ms": 0}),
            serde_json::json!({"fraction": 0.25, "source": "powermetrics", "age_ms": 12001}),
        ] {
            let mut invalid_metrics = encoded.clone();
            invalid_metrics["gpu_active_residency"] = invalid;
            let decoded: RuntimeMetrics = serde_json::from_value(invalid_metrics).unwrap();
            assert!(!observation_from_metrics(&decoded, 1, 1, 1000, 0.0, 0.0).is_finite());
        }
    }

    #[test]
    fn integrity_jepa_missing_sources_do_not_become_healthy_zeroes() {
        let mut metrics = measured_metrics();
        metrics.memory_pressure_sample_fresh = false;
        assert!(!observation_from_metrics(&metrics, 1, 1, 1000, 0.0, 0.0).is_finite());
        metrics.memory_pressure_sample_fresh = true;
        metrics.swap_total_bytes = 0;
        assert!(!observation_from_metrics(&metrics, 1, 1, 1000, 0.0, 0.0).is_finite());
        metrics.swap_total_bytes = 1024;
        metrics.gpu_active_residency = None;
        assert!(!observation_from_metrics(&metrics, 1, 1, 1000, 0.0, 0.0).is_finite());
        metrics.gpu_active_residency = measured_metrics().gpu_active_residency;
        metrics.user_interaction_p95_ms = None;
        assert!(!observation_from_metrics(&metrics, 1, 1, 1000, 0.0, 0.0).is_finite());
    }

    #[test]
    fn integrity_jepa_invalid_raw_sources_are_not_normalized_into_measurements() {
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let mut m = measured_metrics();
            m.p95_cycle_ms = bad;
            assert!(!observation_from_metrics(&m, 1, 1, 1000, 0.0, 0.0).is_finite());
            m = measured_metrics();
            m.gpu_active_residency =
                GpuActiveResidency::from_sample(bad, GpuResidencySource::IoReport, Duration::ZERO);
            assert!(!observation_from_metrics(&m, 1, 1, 1000, 0.0, 0.0).is_finite());
            m = measured_metrics();
            m.memory_pressure = bad;
            assert!(!observation_from_metrics(&m, 1, 1, 1000, 0.0, 0.0).is_finite());
        }
    }

    #[test]
    fn integrity_unavailable_input_invalidates_held_forecasts_not_weights() {
        let mut core = CognitiveCore::new();
        let metrics = measured_metrics();
        core.tick(
            observation_from_metrics(&metrics, 1, 1, 1000, 0.0, 0.0),
            &["noop"],
            false,
            false,
            true,
        );
        let hash = core.jepa.encoder_hash();
        assert!(core.forecast(&["noop"]).is_some());
        let mut missing = metrics;
        missing.memory_pressure_sample_fresh = false;
        let mut world = WorldModel::from_parts(
            &apollo_engine::engine::causal_graph::CausalGraph::new(),
            &apollo_engine::engine::outcome_tracker::OutcomeTracker::new(),
            1.0,
        );
        let status = tick(
            &mut core,
            &missing,
            &mut world,
            1,
            2,
            2000,
            true,
            false,
            false,
            &["noop"],
            0.0,
            0.0,
        );
        assert_eq!(status.abstain_reason, "pressure-stale");
        assert!(core.forecast(&["noop"]).is_none());
        assert_eq!(core.jepa.encoder_hash(), hash);
    }

    #[test]
    fn integrity_parked_tick_withholds_the_previous_forecast() {
        let mut core = CognitiveCore::new();
        let metrics = measured_metrics();
        core.tick(
            observation_from_metrics(&metrics, 1, 1, 1000, 0.0, 0.0),
            &["noop"],
            false,
            false,
            true,
        );
        assert!(core.forecast(&["noop"]).is_some());
        let mut world = WorldModel::default();
        let status = tick(
            &mut core,
            &metrics,
            &mut world,
            1,
            2,
            2000,
            false,
            false,
            false,
            &["noop"],
            0.0,
            0.0,
        );
        assert_eq!(status.abstain_reason, "parked");
        assert!(core.forecast(&["noop"]).is_none());
    }
}

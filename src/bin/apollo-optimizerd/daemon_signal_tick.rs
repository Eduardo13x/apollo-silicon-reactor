//! # Daemon Signal Tick
//!
//! Per-cycle signal intelligence assembly extracted from main.rs (Wave 14).
//! [Fowler 2004] Strangler Fig — pure move, no semantic change.
//!
//! ## Responsibilities
//! - Run SignalIntelligence.tick() (Kalman + CUSUM + Entropy + Hazard + LV + MPC)
//! - Apply Darwin-Boltzmann anomaly scoring and record TelemetryVector
//! - Wire fluidity signals into SignalDigest
//! - Compute last_pressure_velocity (D-term) and cache entropy_anomaly
//!
//! ## Ordering invariant
//! Must run AFTER fluidity_state, thermal_emergency, cycle_hw_snap, and
//! cycle_dt_secs are computed for this cycle. Uses lctx.signal_intel (&mut).
//! [NLM warning: pass cycle_dt_secs as parameter — never recalculate it here
//!  to avoid the mid-loop reset bug (dac6de9) that corrupted ODE models.]

use std::time::{Duration, Instant};

use apollo_engine::collector::SystemSnapshot;
use apollo_engine::engine::background_collectors::PressureData;
use apollo_engine::engine::daemon_helpers::audit_log;
use apollo_engine::engine::daemon_state::SharedState;
use apollo_engine::engine::evolved_anomaly::EvolvedAnomalyDetector;
use apollo_engine::engine::fluidity::FluidityState;
use apollo_engine::engine::lock_ext::LockRecover;
use apollo_engine::engine::model_calibration::paired_forecast::{
    ForecastSelection, PairedForecastGate,
};
use apollo_engine::engine::signal_intelligence::{SignalDigest, SignalIntelligence};
use apollo_engine::engine::telemetry_logger::{TelemetryLogger, TelemetryVector};
use apollo_engine::engine::types::{NativeResourceForecast, ResourceForecastAxis};
use apollo_engine::engine::workload_classifier::WorkloadMode;

const RESOURCE_HORIZON: Duration = Duration::from_secs(5);
const RESOURCE_WINDOW: Duration = Duration::from_secs(2);

struct PendingResourceForecast {
    target: Instant,
    candidate: f64,
    persistence: f64,
    selection: ForecastSelection,
    shadow: Option<f64>,
}

/// Learn the fraction of the extrapolated change that actually materializes.
/// A decaying, scale-free fit through the origin, never an actuator input.
#[derive(Default)]
struct TrendFit {
    cross: f64,
    power: f64,
    last: Option<Instant>,
}

impl TrendFit {
    fn predict(&mut self, now: Instant, base: f64, trend: f64) -> f64 {
        if self
            .last
            .is_some_and(|at| now.saturating_duration_since(at) > Duration::from_secs(300))
        {
            *self = Self::default();
        }
        let weight = if self.power > 0.0 {
            (self.cross / self.power).clamp(0.0, 1.0)
        } else {
            0.0
        };
        base + weight * (trend - base)
    }

    fn learn(&mut self, at: Instant, base: f64, trend: f64, actual: f64) {
        let scale = base.max(trend).max(actual).max(1.0);
        let x = (trend - base) / scale;
        let y = (actual - base) / scale;
        self.cross = 0.9375 * self.cross + x * y;
        self.power = 0.9375 * self.power + x * x;
        self.last = Some(at);
    }
}

#[derive(Default)]
struct ResourceSeries {
    previous: Option<(Instant, f64)>,
    watermark: Option<Instant>,
    pending: Option<PendingResourceForecast>,
    metrics: ResourceForecastAxis,
    gates: [PairedForecastGate; 4],
    fits: [TrendFit; 4],
    context: usize,
    allowed: bool,
}

impl ResourceSeries {
    fn invalidate(&mut self) {
        self.gates = Default::default();
        self.fits = Default::default();
        self.metrics.context_pairs = 0;
        self.allowed = false;
        self.break_window();
    }

    fn configure(&mut self, context: usize, allowed: bool) {
        if self.context != context || self.allowed != allowed {
            self.break_window();
        }
        self.context = context;
        self.allowed = allowed;
    }

    fn break_window(&mut self) {
        self.previous = None;
        self.finish_censored();
    }

    fn finish_censored(&mut self) {
        if self.pending.take().is_some() {
            self.metrics.censored = self.metrics.censored.saturating_add(1);
        }
        self.metrics.pending_5s = None;
        self.metrics.selected_5s = None;
        self.metrics.selection = ForecastSelection::Unavailable;
    }

    fn observe(&mut self, now: Instant, sample: Option<(Instant, f64)>, cpu: bool) {
        self.gates[self.context].expire(now);
        self.metrics.context_pairs = self.gates[self.context].matched();
        // Resolve using acquisition time, never the cycle time or a copied cache.
        let sample = sample.filter(|(at, v)| {
            v.is_finite()
                && *v >= 0.0
                && (!cpu || *v <= 1.0)
                && now
                    .checked_duration_since(*at)
                    .is_some_and(|age| age <= RESOURCE_WINDOW)
        });
        if let Some((at, value)) = sample {
            if self.watermark.is_none_or(|prev| at > prev) {
                self.watermark = Some(at);
                if let Some(f) = self.pending.as_ref().filter(|f| at >= f.target) {
                    if at - f.target <= RESOURCE_WINDOW {
                        let n = self.metrics.scores.saturating_add(1);
                        fn update(mean: &mut Option<f64>, error: f64, n: u64) {
                            let old = mean.unwrap_or(0.0);
                            *mean = Some(old + (error - old) / n as f64);
                        }
                        let model = (f.candidate - value).abs();
                        let baseline = (f.persistence - value).abs();
                        self.metrics.selection_audit.record(
                            f.persistence,
                            if f.selection == ForecastSelection::Candidate {
                                f.candidate
                            } else {
                                f.persistence
                            },
                            value,
                        );
                        // Grade the choice frozen at issue, not the winner after
                        // observing this label. Restricted periods are descriptive only.
                        let picked = if f.selection == ForecastSelection::Candidate {
                            self.metrics.selected_model_pairs =
                                self.metrics.selected_model_pairs.saturating_add(1);
                            model
                        } else {
                            baseline
                        };
                        update(&mut self.metrics.candidate_mae, model, n);
                        update(&mut self.metrics.persistence_mae, baseline, n);
                        update(&mut self.metrics.selected_mae, picked, n);
                        if self.allowed && f.selection != ForecastSelection::BaselineBudget {
                            if let Some(shadow) = f.shadow {
                                self.metrics
                                    .shadow_audit
                                    .record(f.persistence, shadow, value);
                                self.fits[self.context].learn(
                                    at,
                                    f.persistence,
                                    f.candidate,
                                    value,
                                );
                            }
                            let gate = &mut self.gates[self.context];
                            if cpu {
                                gate.record_errors(at, baseline, model);
                            } else {
                                gate.record_rate_errors(at, baseline, model);
                            }
                            self.metrics.context_pairs = gate.matched();
                        }
                        self.metrics.scores = n;
                        self.pending = None;
                        self.metrics.pending_5s = None;
                        self.metrics.selected_5s = None;
                        self.metrics.selection = ForecastSelection::Unavailable;
                    } else {
                        self.finish_censored();
                    }
                }
                if self.pending.is_none() {
                    if let Some((last_at, last)) = self.previous {
                        let dt = (at - last_at).as_secs_f64();
                        if (0.15..=3.0).contains(&dt) {
                            let limit = if cpu { 0.30 } else { value.max(last) };
                            let lead = RESOURCE_HORIZON + now.saturating_duration_since(at);
                            let projected = value
                                + ((value - last) * lead.as_secs_f64() / dt).clamp(-limit, limit);
                            let candidate = if cpu {
                                projected.clamp(0.0, 1.0)
                            } else {
                                projected.max(0.0)
                            };
                            if candidate.is_finite() {
                                let selection = self.gates[self.context].selection(self.allowed);
                                self.pending = Some(PendingResourceForecast {
                                    target: now + RESOURCE_HORIZON,
                                    candidate,
                                    persistence: value,
                                    selection,
                                    shadow: self.allowed.then(|| {
                                        self.fits[self.context].predict(now, value, candidate)
                                    }),
                                });
                                self.metrics.pending_5s = Some(candidate);
                                self.metrics.selection = selection;
                                self.metrics.selected_5s =
                                    Some(if selection == ForecastSelection::Candidate {
                                        candidate
                                    } else {
                                        value
                                    });
                            }
                        }
                    }
                }
                self.previous = Some((at, value));
            } else if self
                .previous
                .is_some_and(|(prev, prior)| at < prev || (prev == at && prior != value))
            {
                self.break_window();
            }
        } else {
            self.break_window();
        }
        if self
            .pending
            .as_ref()
            .is_some_and(|f| now > f.target + RESOURCE_WINDOW)
        {
            self.finish_censored();
        }
    }
}

/// Independent, bounded descriptive forecasts. No axis can authorize an actuator.
#[derive(Default)]
pub(super) struct NativeResourceProjector {
    scope: Option<(u64, WorkloadMode)>,
    last_cycle: Option<u64>,
    cpu: ResourceSeries,
    system_cpu: ResourceSeries,
    vm: ResourceSeries,
}

use apollo_engine::engine::model_calibration::expert_memory::NativeFits;

impl NativeResourceProjector {
    pub(super) fn fit_snapshot(&self) -> Option<NativeFits> {
        self.scope?;
        Some(
            [&self.cpu, &self.system_cpu, &self.vm]
                .map(|axis| axis.fits.each_ref().map(|fit| [fit.cross, fit.power])),
        )
    }

    // Only seed the first observation. No prior timestamps, gates or pending
    // targets cross the process boundary.
    pub(super) fn seed_fits(&mut self, fits: NativeFits, now: Instant) {
        for (axis, row) in [&mut self.cpu, &mut self.system_cpu, &mut self.vm]
            .into_iter()
            .zip(fits)
        {
            axis.fits = row.map(|[cross, power]| TrendFit {
                cross,
                power,
                last: Some(now),
            });
        }
    }
    pub(super) fn invalidate(&mut self) {
        self.scope = None;
        self.last_cycle = None;
        self.cpu.invalidate();
        self.system_cpu.invalidate();
        self.vm.invalidate();
    }

    pub(super) fn tick(
        &mut self,
        cycle: u64,
        now: Instant,
        pd: &PressureData,
        scope: Option<(u64, WorkloadMode)>,
        since: Option<Instant>,
        allow_candidate: bool,
    ) -> NativeResourceForecast {
        let scope = scope.filter(|(revision, _)| *revision != 0 && cycle != 0);
        if self.scope.map(|s| s.0) != scope.map(|s| s.0) || scope.is_none() {
            self.invalidate();
        } else if self
            .last_cycle
            .is_some_and(|prev| prev.checked_add(1) != Some(cycle))
        {
            // An unobserved cycle cannot attest an unchanged budget or workload.
            self.cpu.break_window();
            self.system_cpu.break_window();
            self.vm.break_window();
        }
        self.last_cycle = Some(cycle);
        self.scope = scope;
        if let Some((_, workload)) = scope {
            let context = match workload {
                WorkloadMode::Idle => 0,
                WorkloadMode::Build => 1,
                WorkloadMode::LlmInference => 2,
                WorkloadMode::Browsing => 3,
            };
            for axis in [&mut self.cpu, &mut self.system_cpu, &mut self.vm] {
                axis.configure(context, allow_candidate);
            }
            let cpu = host_cpu_after(pd, now, since);
            // vm_recovery_rate spans at most three seconds. Do not seed a
            // post-resume model from a delta that may include pre-sleep ticks.
            let vm = pd
                .physical_vm_sample_at()
                .filter(|at| {
                    since.is_none_or(|floor| {
                        at.saturating_duration_since(floor) > Duration::from_secs(3)
                    })
                })
                .zip(pd.vm_recovery_bytes_per_sec);
            self.cpu.observe(
                now,
                cpu.map(|(at, _)| (at, pd.cpu_saturation.max_busy)),
                true,
            );
            self.system_cpu.observe(
                now,
                cpu.and_then(|(at, busy)| {
                    pd.cpu_saturation
                        .mean_system
                        .filter(|system| (0.0..=busy).contains(system))
                        .map(|v| (at, v))
                }),
                true,
            );
            self.vm.observe(now, vm, false);
        }
        NativeResourceForecast {
            busiest_core_fraction: self.cpu.metrics.clone(),
            system_cpu_fraction: self.system_cpu.metrics.clone(),
            vm_recovery_bytes_per_sec: self.vm.metrics.clone(),
        }
    }
}

/// A Mach delta straddling sleep or pause is not a post-resume observation.
pub(super) fn host_cpu_after(
    pd: &PressureData,
    now: Instant,
    since: Option<Instant>,
) -> Option<(Instant, f64)> {
    let sample = super::kernel_outlook_cpu_receipt(pd, now)?;
    if let Some(floor) = since {
        let start = pd.cpu_saturation.interval_start?;
        if start <= floor || start >= sample.0 {
            return None;
        }
    }
    Some(sample)
}

pub struct SignalTickOutput {
    pub signal_digest: SignalDigest,
    pub last_pressure_velocity: f64,
    pub entropy_anomaly: f64,
}

/// Per-cycle signal intelligence pass.
///
/// # Parameters
/// - `signal_intel` — mutable ref to lctx.signal_intel
/// - `snapshot` — system snapshot for this cycle
/// - `cycle_dt_secs` — inter-cycle delta (MUST be passed in, never re-measured here)
/// - `battery_percentage` / `battery_is_charging` — from power_mgr.battery_status
/// - `thermal_emergency` — from thermal_action.force_ecores
/// - `package_watts` — from cycle_hw_snap (None if IOKit unavailable)
/// - `hardware_cores` — startup capability detection for power normalization
/// - `hour_of_day` — for workload-aware bias
/// - `state` — SharedState (policy lock for workload bias)
/// - `darwin_anomaly` — Darwin-Boltzmann anomaly detector (mutable)
/// - `telemetry_logger` — ring-buffer logger (mutable)
/// - `fluidity_state` — fluidity state (read-only after fluidity tick ran)
/// - `cycle_count` — for DBAD audit rate gate
#[allow(clippy::too_many_arguments)]
pub fn run_signal_tick(
    signal_intel: &mut SignalIntelligence,
    snapshot: &SystemSnapshot,
    cycle_dt_secs: f64,
    battery_percentage: u32,
    battery_is_charging: bool,
    thermal_emergency: bool,
    package_watts: Option<f32>,
    hardware_cores: u32,
    hour_of_day: u8,
    state: &SharedState,
    darwin_anomaly: &mut EvolvedAnomalyDetector,
    telemetry_logger: &mut TelemetryLogger,
    fluidity_state: &FluidityState,
    cycle_count: u64,
) -> SignalTickOutput {
    // ── Signal intelligence tick ─────────────────────────────────────────────
    // Kalman + CUSUM + Entropy + Hazard + LV + MPC.
    let signal_digest = {
        let cpu_vals: Vec<f64> = snapshot
            .top_processes
            .iter()
            .map(|p| p.cpu_usage as f64)
            .collect();
        let mem_vals: Vec<f64> = snapshot
            .top_processes
            .iter()
            .map(|p| p.memory_usage as f64)
            .collect();
        let (dom_name, dom_bytes) = snapshot
            .top_processes
            .iter()
            .max_by_key(|p| p.memory_usage)
            .map(|p| (p.name.as_str(), p.memory_usage))
            .unwrap_or(("", 0));
        let total_used: u64 = snapshot.top_processes.iter().map(|p| p.memory_usage).sum();
        let swap_ratio = if snapshot.pressure.swap_total_bytes > 0 {
            snapshot.pressure.swap_used_bytes as f64 / snapshot.pressure.swap_total_bytes as f64
        } else {
            0.0
        };
        // Energy-aware routing: shift subsystem thresholds by battery/thermal.
        signal_intel.set_energy_bias(battery_percentage, battery_is_charging, thermal_emergency);
        // Power-aware bias scales against the detected hardware envelope.
        if let Some(pkg_w) = package_watts {
            signal_intel.adjust_bias_for_power(pkg_w, hardware_cores);
        }
        // Workload-aware bias: heavy workloads (Coding/VideoEdit) spike pressure
        // fast — engage optimizer 2pp earlier during those hours.
        {
            let wl = state
                .policy
                .lock_recover()
                .adaptive_governor
                .user_profile
                .likely_workload_at_hour(hour_of_day);
            signal_intel.adjust_bias_for_workload(wl);
        }
        // UserProfile hygiene — once per ~hour (720 cycles ≈ 60 min @ 5s/cycle).
        // Apps idle >30d decay (total_foreground_secs *= 0.5); idle >90d evict
        // unless their lifetime usage is high (>50h grace window). Keeps
        // process_relevance reflecting current habits and prevents the model
        // from protecting ghosts of uninstalled apps.
        if cycle_count.is_multiple_of(720) {
            const DECAY_AFTER_SECS: u64 = 30 * 86_400; // 30 days
            const EVICT_AFTER_SECS: u64 = 90 * 86_400; // 90 days
            const DECAY_FACTOR: f32 = 0.5;
            const HIGH_USAGE_GRACE_SECS: u64 = 50 * 3_600; // 50 hours lifetime
            let evicted = state
                .policy
                .lock_recover()
                .adaptive_governor
                .user_profile
                .prune_stale(
                    DECAY_AFTER_SECS,
                    EVICT_AFTER_SECS,
                    DECAY_FACTOR,
                    HIGH_USAGE_GRACE_SECS,
                );
            if evicted > 0 {
                audit_log(&serde_json::json!({
                    "event": "user_profile_prune",
                    "evicted": evicted,
                }));
            }
        }
        // Fight-hunt fix (2026-06-10): learn from PHYSICAL pressure, not the
        // effective (battery/thermal-boosted) value the aggregator wrote back
        // into `memory_pressure`. Boosted inputs taught the Kalman/hazard
        // models that "battery = high memory pressure" — false baselines.
        // Fallback to effective when raw is unset (cold-start / tests).
        let physical_pressure = if snapshot.pressure.memory_pressure_raw > 0.0 {
            snapshot.pressure.memory_pressure_raw
        } else {
            snapshot.pressure.memory_pressure
        };
        signal_intel.tick(
            physical_pressure,
            snapshot.pressure.swap_delta_bytes_per_sec,
            swap_ratio,
            physical_pressure, // compressor proxy
            &cpu_vals,
            &mem_vals,
            dom_name,
            dom_bytes,
            total_used,
            snapshot.memory.total_ram,
            cycle_dt_secs,
        )
    };

    // ── Darwin-Boltzmann anomaly scoring + TelemetryVector ───────────────────
    // Feed signal digest into Hopfield memory + evolving SAE population for
    // learned anomaly detection. [Tuli et al. 2022]
    let signal_digest = {
        let mut d = signal_digest;
        if d.pressure_smooth >= 0.30 {
            d.memory_scan_available = true;
        }
        let dom_share = {
            let max_mem = snapshot
                .top_processes
                .iter()
                .map(|p| p.memory_usage)
                .max()
                .unwrap_or(0) as f64;
            let total = snapshot.memory.total_ram as f64;
            if total > 0.0 {
                (max_mem / total) as f32
            } else {
                0.0
            }
        };
        let thermal_score = match snapshot.pressure.thermal_level.as_str() {
            "nominal" => 0.0f32,
            "light" => 0.33,
            "serious" => 0.66,
            "critical" => 1.0,
            _ => 0.0,
        };
        let cpu_total = snapshot
            .top_processes
            .iter()
            .map(|p| p.cpu_usage)
            .sum::<f32>()
            / 100.0;
        let active_count = (snapshot.top_processes.len() as f32 / 200.0).min(1.0);
        let tv = TelemetryVector {
            pressure_smooth: d.pressure_smooth as f32,
            pressure_velocity: d.pressure_velocity as f32,
            pressure_predicted_5s: d.pressure_predicted_5s as f32,
            swap_velocity_smooth: (d.swap_velocity_smooth as f32).clamp(-5.0, 5.0),
            pressure_integral: d.pressure_integral as f32,
            cusum_score: d.cusum_score as f32,
            entropy_anomaly: d.entropy_anomaly as f32,
            p_oom_30s: d.p_oom_30s as f32,
            monopoly_risk: d.monopoly_risk as f32,
            urgency: d.urgency as f32,
            cpu_total: cpu_total.min(1.0),
            compressor_ratio: snapshot.pressure.memory_pressure as f32,
            dominant_share: dom_share,
            latency_score: 0.0,
            active_proc_count: active_count,
            thermal_score,
        };
        d.transformer_anomaly = darwin_anomaly.score(tv.as_f32_slice(), d.pressure_smooth as f32);
        // Record to TelemetryLogger ring buffer. record() self-triggers disk dumps
        // (event-triggered at OOM/urgency/latency thresholds, periodic ~10 min).
        // [Welch 1967, Tuli et al. 2022]
        telemetry_logger.record(tv);
        if d.transformer_anomaly > 0.3 || cycle_count.is_multiple_of(60) {
            audit_log(&serde_json::json!({
                "event": "dbad_score",
                "score": (d.transformer_anomaly * 1000.0).round() / 1000.0,
                "alpha": (darwin_anomaly.alpha() * 100.0).round() / 100.0,
                "samples": darwin_anomaly.sample_count(),
                "ready": darwin_anomaly.is_ready(),
                "pressure": (d.pressure_smooth * 1000.0).round() / 1000.0,
            }));
        }
        // Fluidity signals → SignalDigest.
        // [Jain 1991] Composite urgency includes fluidity degradation.
        d.fluidity_score = fluidity_state.fluidity_ema;
        d.window_op_active = fluidity_state.window_op_active();
        d.app_launching = fluidity_state.launch_active;
        if fluidity_state.fluidity_degraded {
            let fluidity_urgency = ((0.65 - fluidity_state.fluidity_ema as f64) * 0.4).max(0.0);
            d.urgency = (d.urgency + fluidity_urgency).min(1.0);
        }
        d
    };

    // ── D-term: last_pressure_velocity ──────────────────────────────────────
    // Use MV8 velocity when P[1,1] ≤ Q[1]=0.005 (converged).
    // Fallback to 1D KF until MV8 velocity covariance has stabilized.
    // [NotebookLM: gated switch prevents 200× velocity noise from cold start]
    let last_pressure_velocity = if signal_intel.kf_mv_velocity_converged() {
        signal_intel.kf_mv_pressure_velocity()
    } else {
        signal_digest.pressure_velocity
    };

    // G12: cache entropy_anomaly for next cycle's DRAM BP proxy.
    let entropy_anomaly = signal_digest.entropy_anomaly;

    SignalTickOutput {
        signal_digest,
        last_pressure_velocity,
        entropy_anomaly,
    }
}

#[cfg(test)]
mod resource_forecast_tests {
    use super::*;

    fn at(t: Instant, secs: u64) -> Instant {
        t + Duration::from_secs(secs)
    }

    #[test]
    fn shadow_fits_only_resolved_local_changes_and_forgets_after_expiry() {
        let t = Instant::now();
        let mut s = ResourceSeries::default();
        s.configure(1, true);
        let step = |s: &mut ResourceSeries, sec, v| {
            s.observe(at(t, sec), Some((at(t, sec), v)), true);
        };
        step(&mut s, 0, 0.1);
        step(&mut s, 1, 0.15);
        step(&mut s, 6, 0.275);
        assert_eq!(s.metrics.shadow_audit.changed, 0);
        step(&mut s, 10, 0.1);
        step(&mut s, 11, 0.15);
        let shadow = s.pending.as_ref().unwrap().shadow.unwrap();
        assert!((shadow - 0.275).abs() < 1e-9);
        assert_eq!(s.metrics.selected_5s, Some(0.15));
        step(&mut s, 16, 0.275);
        assert_eq!(s.metrics.shadow_audit.wins, 1);
        assert_eq!(s.metrics.selection_audit.changed, 0);
        s.configure(2, false);
        step(&mut s, 20, 0.1);
        step(&mut s, 21, 0.15);
        assert!(s.pending.as_ref().unwrap().shadow.is_none());
        step(&mut s, 26, 0.275);
        assert_eq!(s.metrics.shadow_audit.pairs, 2);
        assert_eq!(s.fits[2].predict(at(t, 30), 0.15, 0.4), 0.15);
        assert_eq!(s.fits[1].predict(at(t, 317), 0.15, 0.4), 0.15);
    }

    #[test]
    fn selected_error_is_prospective_and_loss_of_skill_returns_to_persistence() {
        let t = Instant::now();
        let mut s = ResourceSeries::default();
        s.configure(1, true);
        for i in 0..41 {
            let start = at(t, i * 10);
            s.observe(start, Some((start, 0.10)), true);
            let issue = at(start, 1);
            s.observe(issue, Some((issue, 0.14)), true);
            let uses_model = (16..24).contains(&i) || i == 40;
            let picked = s.metrics.selected_5s.unwrap();
            assert_eq!(
                s.metrics.selection == ForecastSelection::Candidate,
                uses_model
            );
            assert!((picked - if uses_model { 0.34 } else { 0.14 }).abs() < 1e-9);
            let label = at(start, 6);
            let actual = if (16..24).contains(&i) { 0.14 } else { 0.34 };
            s.observe(label, Some((label, actual)), true);
            s.observe(label, Some((label, actual)), true);
            assert_eq!(s.metrics.scores, i + 1);
            assert_eq!(s.metrics.context_pairs, i + 1);
            if i == 15 {
                assert_eq!(s.metrics.selected_model_pairs, 0);
                assert!(s.metrics.candidate_mae.unwrap() < 1e-9);
                assert!((s.metrics.selected_mae.unwrap() - 0.20).abs() < 1e-9);
            }
        }
        assert_eq!(s.metrics.selected_model_pairs, 9);
        assert!((s.metrics.selected_mae.unwrap() - 8.0 / 41.0).abs() < 1e-9);
    }

    #[test]
    fn trust_is_scoped_and_budget_cannot_train_or_retroactively_select() {
        let t = Instant::now();
        let mut s = ResourceSeries::default();
        for i in 0..16 {
            assert!(s.gates[1].record_errors(at(t, i), 0.30, 0.01));
        }
        let issue = |s: &mut ResourceSeries, sec, context, allow| {
            s.configure(context, allow);
            s.observe(at(t, sec), Some((at(t, sec), 0.1)), true);
            s.observe(at(t, sec + 1), Some((at(t, sec + 1), 0.15)), true);
            s.metrics.selection
        };
        assert_eq!(issue(&mut s, 16, 1, true), ForecastSelection::Candidate);
        assert_eq!(
            issue(&mut s, 18, 3, true),
            ForecastSelection::BaselineWarmup
        );
        assert_eq!(s.metrics.context_pairs, 0);
        assert_eq!(
            issue(&mut s, 20, 1, false),
            ForecastSelection::BaselineBudget
        );
        assert_eq!(s.metrics.censored, 2);
        s.observe(at(t, 26), Some((at(t, 26), 0.4)), true);
        assert_eq!(s.metrics.context_pairs, 16);
        assert_eq!(s.metrics.selected_model_pairs, 0);
        assert_eq!(issue(&mut s, 30, 1, true), ForecastSelection::Candidate);
        assert_eq!(
            issue(&mut s, 340, 1, true),
            ForecastSelection::BaselineParked
        );
        assert_eq!(s.metrics.context_pairs, 0);
        s.invalidate();
        assert_eq!(
            issue(&mut s, 350, 1, true),
            ForecastSelection::BaselineWarmup
        );
    }

    #[test]
    fn old_resource_metrics_do_not_claim_a_selected_value() {
        let old: ResourceForecastAxis =
            serde_json::from_str(r#"{"pending_5s":0.75,"candidate_mae":0.05,"scores":500}"#)
                .unwrap();
        assert_eq!(old.selection, ForecastSelection::Unavailable);
        assert_eq!(old.selected_5s, None);
        assert_eq!(old.selected_mae, None);
        assert_eq!(old.context_pairs, 0);
    }

    #[test]
    fn forecast_starts_at_issuance_and_scores_both_estimates_once() {
        let t = Instant::now();
        let mut s = ResourceSeries::default();
        s.observe(t, Some((t, 0.1)), true);
        s.observe(at(t, 3), Some((at(t, 1), 0.3)), true);
        assert!((s.metrics.pending_5s.unwrap() - 0.6).abs() < 1e-9);
        s.observe(at(t, 6), Some((at(t, 6), 0.9)), true);
        s.observe(at(t, 8), Some((at(t, 6), 0.9)), true);
        assert_eq!(s.metrics.scores, 0, "old sample + 5s is not issuance + 5s");
        s.observe(at(t, 9), Some((at(t, 8), 0.5)), true);
        assert_eq!(s.metrics.scores, 1);
        assert!((s.metrics.candidate_mae.unwrap() - 0.1).abs() < 1e-9);
        assert!((s.metrics.persistence_mae.unwrap() - 0.2).abs() < 1e-9);
        s.observe(at(t, 10), Some((at(t, 8), 0.5)), true);
        assert_eq!(s.metrics.scores, 1);
    }

    #[test]
    fn system_cpu_is_shadow_only_and_requires_a_complete_post_wake_interval() {
        let end = Instant::now();
        let t = end - Duration::from_secs(10);
        let mut p = NativeResourceProjector::default();
        let mut pd = PressureData::default();
        pd.cpu_saturation.per_core_busy = vec![0.7];
        pd.cpu_saturation.mean_busy = 0.7;
        pd.cpu_saturation.max_busy = 0.7;
        let mut cycle = 0;
        let mut step = |sec, value| {
            cycle += 1;
            let now = at(t, sec);
            pd.cpu_generation = sec;
            pd.cpu_sampled_at = Some(now);
            pd.cpu_saturation.interval_start = Some(at(t, sec - 1));
            pd.cpu_saturation.mean_system = Some(value);
            p.tick(
                cycle,
                now,
                &pd,
                Some((1, WorkloadMode::Idle)),
                Some(t),
                true,
            )
            .system_cpu_fraction
        };
        assert!(step(1, 0.4).pending_5s.is_none());
        assert!(step(2, 0.1).pending_5s.is_none());
        assert!(step(3, 0.12).pending_5s.is_some());
        assert_eq!(step(3, 0.12).scores, 0);
        let scored = step(8, 0.22);
        assert_eq!(scored.scores, 1);
        assert!(scored.candidate_mae.unwrap() < 1e-9);
        assert!((scored.persistence_mae.unwrap() - 0.10).abs() < 1e-9);
    }

    #[test]
    fn cycle_gap_censors_an_otherwise_timely_label_and_revision_retires_skill() {
        let t = Instant::now() - Duration::from_secs(12);
        let mut p = NativeResourceProjector::default();
        let mut pd = PressureData::default();
        pd.cpu_saturation.per_core_busy = vec![0.6];
        pd.cpu_saturation.mean_busy = 0.6;
        pd.cpu_saturation.max_busy = 0.6;
        let mut step = |cycle, sec, revision| {
            let now = at(t, sec);
            pd.cpu_generation = cycle;
            pd.cpu_sampled_at = Some(now);
            p.tick(
                cycle,
                now,
                &pd,
                Some((revision, WorkloadMode::Idle)),
                None,
                true,
            )
            .busiest_core_fraction
        };
        step(1, 0, 1);
        assert!(step(2, 1, 1).selected_5s.is_some());
        let gap = step(4, 6, 1);
        assert_eq!((gap.scores, gap.censored), (0, 1));
        assert!(step(5, 7, 1).selected_5s.is_some());
        assert_eq!(step(6, 12, 1).context_pairs, 1);
        let reset = step(7, 12, 2);
        assert_eq!((reset.context_pairs, reset.scores), (0, 1));
    }

    #[test]
    fn reversed_sample_censors_pending_label() {
        let t = Instant::now();
        let mut s = ResourceSeries::default();
        s.observe(t, Some((t, 0.5)), true);
        s.observe(at(t, 1), Some((at(t, 1), 0.6)), true);
        s.observe(at(t, 2), Some((t, 0.5)), true);
        s.observe(at(t, 6), Some((at(t, 6), 0.9)), true);
        assert_eq!((s.metrics.censored, s.metrics.scores), (1, 0));
    }

    #[test]
    fn missing_and_conflicting_receipts_never_score_or_cross_scope() {
        let t = Instant::now();
        let mut s = ResourceSeries::default();
        s.observe(t, Some((t, 2048.0)), false);
        s.observe(at(t, 1), Some((at(t, 1), 4096.0)), false);
        assert!(s.metrics.pending_5s.is_some());
        s.observe(at(t, 9), None, false);
        assert_eq!((s.metrics.scores, s.metrics.censored), (0, 1));
        s.observe(at(t, 10), Some((at(t, 10), 100.0)), false);
        s.observe(at(t, 11), Some((at(t, 11), 0.0)), false);
        assert_eq!(s.metrics.pending_5s, Some(0.0));
        s.observe(at(t, 11), Some((at(t, 11), 4096.0)), false);
        assert_eq!((s.metrics.scores, s.metrics.censored), (0, 2));
        s.observe(at(t, 12), Some((at(t, 12), 1024.0)), false);
        s.observe(at(t, 13), Some((at(t, 13), 2048.0)), false);
        s.invalidate();
        assert_eq!((s.metrics.scores, s.metrics.censored), (0, 3));
        assert_eq!(s.metrics.pending_5s, None);
    }

    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "physical observation, run manually; no daemon or resources modified"]
    fn native_forecast_scores_future_mach_acquisitions() {
        let collector = apollo_engine::engine::background_collectors::PressureCollector::spawn(
            Duration::from_millis(500),
        );
        let mut p = NativeResourceProjector::default();
        let until = Instant::now() + Duration::from_secs(13);
        let mut candidates_printed = (false, false);
        let mut cycle = 0;
        while Instant::now() < until {
            cycle += 1;
            let metrics = p.tick(
                cycle,
                Instant::now(),
                &collector.latest(),
                Some((1, WorkloadMode::Idle)),
                None,
                true,
            );
            let cpu = &metrics.busiest_core_fraction;
            let vm = &metrics.vm_recovery_bytes_per_sec;
            if let (false, Some(value)) = (candidates_printed.0, cpu.pending_5s) {
                println!("preissued busiest-core fraction @5s: {value:.4}");
                candidates_printed.0 = true;
            }
            if let (false, Some(value)) = (candidates_printed.1, vm.pending_5s) {
                println!("preissued VM recovery bytes/s @5s: {value:.0}");
                candidates_printed.1 = true;
            }
            if cpu.scores > 0 && vm.scores > 0 {
                println!(
                    "physical CPU scores={} candidate_MAE={:?} persistence_MAE={:?}",
                    cpu.scores, cpu.candidate_mae, cpu.persistence_mae
                );
                println!(
                    "physical VM scores={} candidate_MAE={:?} persistence_MAE={:?}",
                    vm.scores, vm.candidate_mae, vm.persistence_mae
                );
                assert_eq!(candidates_printed, (true, true));
                return;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        panic!("physical outcome not observed; no synthetic or missing outcome accepted");
    }
}

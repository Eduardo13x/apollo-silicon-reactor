use std::time::{Duration, Instant};

use apollo_engine::engine::model_calibration::paired_forecast::{
    ForecastSelection, PairedForecastGate, SelectionAudit,
};
use apollo_engine::engine::types::{KernelAdvice, KernelOutlook};
use apollo_engine::engine::workload_classifier::WorkloadMode;

const HORIZON: Duration = Duration::from_secs(5);
const PARKED_PROBE_INTERVAL: Duration = Duration::from_secs(30);

#[derive(Clone, Copy)]
pub(super) struct EvaluationScope {
    pub workload: WorkloadMode,
    pub capability_revision: u64,
    pub may_probe: bool,
    pub passive_observation: bool,
}

#[derive(Default)]
pub(super) struct Projector {
    audit: SelectionAudit,
    since_cycle: Option<u64>,
    last_cycle: Option<u64>,
    watermark: Option<(Instant, f64)>,
    previous_cpu: Option<(Instant, f64)>,
    trend: Option<f64>,
    pending: Option<CpuForecast>,
    scope: Option<(WorkloadMode, u64, bool)>,
    gates: [PairedForecastGate; 8],
    last_probe: [Option<Instant>; 8],
    probes: u64,
    scored: u64,
    error_ema: f64,
    persistence_error_ema: f64,
}

struct CpuForecast {
    due: Instant,
    picked: f64,
    forecast: f64,
    persistence: f64,
}

impl Projector {
    fn settle_forecast(&mut self, sample: (Instant, f64), index: usize) {
        let Some(pending) = self.pending.as_ref() else {
            return;
        };
        let Some(lateness) = sample.0.checked_duration_since(pending.due) else {
            return;
        };
        let forecast_error = (pending.forecast - sample.1).abs();
        let baseline_error = (pending.persistence - sample.1).abs();
        let choice = (pending.persistence, pending.picked);
        self.pending = None;
        if lateness > Duration::from_secs(2)
            || !self.gates[index].record_errors(sample.0, baseline_error, forecast_error)
        {
            return;
        }
        self.audit.record(choice.0, choice.1, sample.1);
        let alpha = if self.scored == 0 { 1.0 } else { 0.10 };
        self.error_ema += alpha * (forecast_error - self.error_ema);
        self.persistence_error_ema += alpha * (baseline_error - self.persistence_error_ema);
        self.scored = self.scored.saturating_add(1);
    }

    pub(super) fn invalidate_cpu(&mut self) {
        self.previous_cpu = None;
        self.trend = None;
        self.pending = None;
    }

    fn update_cpu(
        &mut self,
        now: Instant,
        sample: Option<(Instant, f64)>,
        scope: EvaluationScope,
    ) -> (ForecastSelection, Option<f64>, usize) {
        let passive = scope.passive_observation && !scope.may_probe;
        let may_observe = scope.may_probe || passive;
        let identity = (scope.workload, scope.capability_revision, passive);
        if self
            .scope
            .is_some_and(|(_, revision, _)| revision != scope.capability_revision)
        {
            *self = Self::default();
        } else if self.scope != Some(identity) {
            self.invalidate_cpu();
        }
        self.scope = Some(identity);
        let index = 4 * usize::from(passive)
            + match scope.workload {
                WorkloadMode::Idle => 0,
                WorkloadMode::Build => 1,
                WorkloadMode::LlmInference => 2,
                WorkloadMode::Browsing => 3,
            };
        self.gates[index].expire(now);
        let Some(sample) = sample.filter(|&(at, busy)| {
            unit(busy).is_some()
                && now
                    .checked_duration_since(at)
                    .is_some_and(|age| age <= Duration::from_secs(3))
        }) else {
            self.invalidate_cpu();
            return (ForecastSelection::Unavailable, None, index);
        };
        if self
            .watermark
            .is_some_and(|(at, busy)| sample.0 < at || (sample.0 == at && sample.1 != busy))
        {
            self.invalidate_cpu();
            return (ForecastSelection::Unavailable, None, index);
        }
        let repeated = self.watermark == Some(sample);
        self.watermark = Some(sample);
        if !may_observe || scope.capability_revision == 0 {
            self.invalidate_cpu();
            return (ForecastSelection::BaselineBudget, Some(sample.1), index);
        }
        if repeated {
            // Keep the original pending comparison but do not reissue a
            // previously computed horizon as a new five-second estimate.
            self.trend = None;
        } else {
            self.settle_forecast(sample, index);
            let selection = self.gates[index].selection(true);
            let due = self.pending.is_none()
                && ((!passive && selection != ForecastSelection::BaselineParked)
                    || self.last_probe[index].is_none_or(|at| {
                        now.saturating_duration_since(at) >= PARKED_PROBE_INTERVAL
                    }));
            self.trend = if due || (!passive && selection == ForecastSelection::Candidate) {
                self.previous_cpu.and_then(|(at, busy)| {
                    let dt = sample.0.checked_duration_since(at)?.as_secs_f64();
                    (0.15..=6.0).contains(&dt).then(|| {
                        let lead = HORIZON + now.saturating_duration_since(sample.0);
                        (sample.1
                            + ((sample.1 - busy) / dt * lead.as_secs_f64()).clamp(-0.30, 0.30))
                        .clamp(0.0, 1.0)
                    })
                })
            } else {
                None
            };
            if let (true, Some(forecast), Some(deadline)) =
                (due, self.trend, now.checked_add(HORIZON))
            {
                self.pending = Some(CpuForecast {
                    due: deadline,
                    picked: if !passive && selection == ForecastSelection::Candidate {
                        forecast
                    } else {
                        sample.1
                    },
                    forecast,
                    persistence: sample.1,
                });
                self.probes = self.probes.saturating_add(1);
                self.last_probe[index] = Some(now);
            }
            self.previous_cpu = Some(sample);
        }
        let selected = self.gates[index].selection(scope.may_probe);
        if let (ForecastSelection::Candidate, Some(trend)) = (selected, self.trend) {
            (selected, Some(trend), index)
        } else {
            let selected = if selected == ForecastSelection::Candidate {
                ForecastSelection::BaselineWarmup
            } else {
                selected
            };
            (selected, Some(sample.1), index)
        }
    }
}

fn unit(value: f64) -> Option<f64> {
    (0.0..=1.0).contains(&value).then_some(value)
}

impl Projector {
    pub(super) fn project(
        &mut self,
        cycle: u64,
        now: Instant,
        cpu: Option<(Instant, f64)>,
        memory: Option<(f64, f64, f64)>,
        thermal_level: &str,
        scope: EvaluationScope,
    ) -> KernelOutlook {
        let direct_cpu = cpu
            .filter(|(at, busy)| {
                unit(*busy).is_some()
                    && now
                        .checked_duration_since(*at)
                        .is_some_and(|age| age <= Duration::from_secs(3))
            })
            .map(|(_, busy)| busy);
        if self
            .last_cycle
            .is_some_and(|c| c.checked_add(1) != Some(cycle))
        {
            self.invalidate_cpu();
        }
        let (cpu_selection, cpu_busy_5s, cpu_context) = self.update_cpu(now, cpu, scope);
        self.last_cycle = Some(cycle);
        let cpu_audit_since_cycle = *self.since_cycle.get_or_insert(cycle);
        // update_cpu also rejects reordered/conflicting producer samples.
        // A direct reading rejected by that owner cannot bypass the same
        // decision through this parallel observation field.
        let cpu_observed_busy = (cpu_selection != ForecastSelection::Unavailable)
            .then_some(direct_cpu)
            .flatten();
        let (pressure_5s, pressure_30s, oom_risk_30s) = memory
            .map(|(p5, p30, oom)| (unit(p5), unit(p30), unit(oom)))
            .unwrap_or_default();
        let thermal = match thermal_level {
            "nominal" | "moderate" | "serious" | "critical" => Some(thermal_level.to_string()),
            _ => None,
        };
        let advice = if matches!(thermal.as_deref(), Some("serious" | "critical")) {
            KernelAdvice::DeferOptionalForThermal
        } else if pressure_5s.is_some_and(|p| p >= 0.75) {
            KernelAdvice::PreserveMemoryHeadroom
        } else if cpu_busy_5s.is_some_and(|p| p >= 0.85) {
            KernelAdvice::PreserveCpuHeadroom
        } else if pressure_5s.is_none() || cpu_busy_5s.is_none() || thermal.is_none() {
            KernelAdvice::InsufficientSignals
        } else {
            KernelAdvice::NoAdditionalWork
        };
        KernelOutlook {
            source_cycle: cycle,
            cpu_observed_busy,
            cpu_system_busy: None,
            cpu_user_busy: None,
            cpu_max_core_busy: None,
            cpu_pegged_core_fraction: None,
            cpu_capability_revision: scope.capability_revision,
            cpu_busy_5s,
            cpu_forecast_selection: cpu_selection,
            cpu_forecast_workload: Some(scope.workload),
            cpu_passive_observation: scope.passive_observation && !scope.may_probe,
            cpu_context_pairs: self.gates[cpu_context].matched(),
            cpu_selection_generation: self.gates[cpu_context].generation(),
            cpu_shadow_probes: self.probes,
            cpu_forecasts_scored: self.scored,
            cpu_audit_since_cycle,
            cpu_selection_audit: self.audit,
            cpu_forecast_mae_ema: (self.scored > 0).then_some(self.error_ema),
            cpu_persistence_mae_ema: (self.scored > 0).then_some(self.persistence_error_ema),
            pressure_5s,
            pressure_30s,
            oom_risk_30s,
            thermal,
            advice,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCOPE: EvaluationScope = EvaluationScope {
        workload: WorkloadMode::Idle,
        capability_revision: 1,
        may_probe: true,
        passive_observation: false,
    };

    #[test]
    fn parked_probe_is_sparse_and_budget_or_context_change_censors_pending() {
        let t = Instant::now();
        let mut p = Projector::default();
        for n in 0..8 {
            p.gates[0].record_errors(t + Duration::from_secs(n), 0.03, 0.30);
        }
        let t = t + Duration::from_secs(8);
        p.last_probe[0] = Some(t);
        let mut step = |seconds, scope| {
            let now = t + Duration::from_secs(seconds);
            p.project(seconds, now, Some((now, 0.6)), None, "nominal", scope)
        };
        assert_eq!(
            step(0, SCOPE).cpu_forecast_selection,
            ForecastSelection::BaselineParked
        );
        assert_eq!(step(1, SCOPE).cpu_shadow_probes, 0);
        assert_eq!(step(29, SCOPE).cpu_shadow_probes, 0);
        assert_eq!(step(30, SCOPE).cpu_shadow_probes, 1);
        let denied = EvaluationScope {
            may_probe: false,
            ..SCOPE
        };
        assert_eq!(
            step(31, denied).cpu_forecast_selection,
            ForecastSelection::BaselineBudget
        );
        assert_eq!(step(35, SCOPE).cpu_forecasts_scored, 0);
        let browsing = EvaluationScope {
            workload: WorkloadMode::Browsing,
            ..SCOPE
        };
        step(36, browsing);
        assert_eq!(step(37, browsing).cpu_shadow_probes, 2);
        assert_eq!(step(42, SCOPE).cpu_forecasts_scored, 0);
        assert_eq!(step(42, SCOPE).cpu_context_pairs, 8);
        assert_eq!(
            step(
                43,
                EvaluationScope {
                    capability_revision: 2,
                    ..SCOPE
                }
            )
            .cpu_context_pairs,
            0
        );
    }

    #[test]
    fn passive_pairs_are_scored_but_do_not_select_or_cross_into_nominal() {
        let t = Instant::now();
        let mut p = Projector::default();
        let passive = EvaluationScope {
            may_probe: false,
            passive_observation: true,
            ..SCOPE
        };
        let mut cycle = 0;
        let mut sample = |sec, busy, scope| {
            cycle += 1;
            let now = t + Duration::from_secs(sec);
            p.project(cycle, now, Some((now, busy)), None, "nominal", scope)
        };
        sample(1, 0.30, passive);
        let issued = sample(2, 0.35, passive);
        assert_eq!(issued.cpu_busy_5s, Some(0.35));
        assert_eq!(
            issued.cpu_forecast_selection,
            ForecastSelection::BaselineBudget
        );
        assert_eq!(issued.cpu_shadow_probes, 1);
        let observed = sample(7, 0.60, passive);
        assert_eq!(observed.cpu_selection_audit.changed, 0);
        assert_eq!(observed.cpu_selection_audit.pairs, 1);
        assert_eq!(observed.cpu_context_pairs, 1);
        assert!(observed.cpu_passive_observation);
        let normal = sample(8, 0.60, SCOPE);
        assert_eq!(normal.cpu_context_pairs, 0);
        assert_eq!(
            normal.cpu_forecast_selection,
            ForecastSelection::BaselineWarmup
        );
    }

    #[test]
    fn cpu_gap_or_budget_denial_cannot_train_or_seed_the_next_forecast() {
        let t = Instant::now();
        let mut p = Projector::default();
        let mut step = |cycle, second, may_probe| {
            let now = t + Duration::from_secs(second);
            p.project(
                cycle,
                now,
                Some((now, 0.4)),
                None,
                "nominal",
                EvaluationScope { may_probe, ..SCOPE },
            )
        };
        step(1, 0, true);
        assert_eq!(step(2, 1, true).cpu_shadow_probes, 1);
        let gap = step(4, 6, true);
        assert_eq!(gap.cpu_selection_audit.pairs, 0);
        assert_eq!(gap.cpu_observed_busy, Some(0.4));
        step(5, 7, false);
        assert_eq!(step(6, 8, true).cpu_shadow_probes, 1);
    }

    #[test]
    fn cpu_audit_freezes_pick_even_if_cached_input_is_replayed() {
        let t = Instant::now();
        let mut p = Projector::default();
        for n in 0..16 {
            p.gates[0].record_errors(t + Duration::from_secs(n), 0.25, 0.01);
        }
        let base = t + Duration::from_secs(16);
        let mut step = |cycle, now, stamp, value| {
            p.project(
                cycle,
                base + Duration::from_secs(now),
                Some((base + Duration::from_secs(stamp), value)),
                None,
                "nominal",
                SCOPE,
            )
        };
        step(1, 0, 0, 0.4);
        assert_eq!(
            step(2, 1, 1, 0.45).cpu_forecast_selection,
            ForecastSelection::Candidate
        );
        assert_eq!(step(3, 2, 1, 0.45).cpu_busy_5s, Some(0.45));
        let end = step(4, 6, 6, 0.7).cpu_selection_audit;
        assert_eq!((end.pairs, end.changed, end.wins), (1, 1, 1));
        assert!(end.changed_pick_error < 1e-9);
    }

    #[test]
    fn older_metrics_never_inherit_candidate_trust() {
        let legacy: KernelOutlook =
            serde_json::from_str(r#"{"cpu_busy_5s":0.78,"cpu_forecasts_scored":522}"#).unwrap();
        assert_eq!(legacy.cpu_busy_5s, Some(0.78));
        assert_eq!(
            legacy.cpu_forecast_selection,
            ForecastSelection::Unavailable
        );
        assert_eq!(legacy.cpu_context_pairs, 0);
    }

    #[test]
    fn validated_cpu_trend_is_used_only_in_its_own_scope_and_budget() {
        let t = Instant::now();
        let mut projector = Projector::default();
        for n in 0..16 {
            projector.gates[0].record_errors(t + Duration::from_secs(n), 0.25, 0.01);
        }
        let t = t + Duration::from_secs(16);
        projector.project(1, t, Some((t, 0.75)), None, "nominal", SCOPE);
        let next = t + Duration::from_secs(1);
        let candidate = projector.project(2, next, Some((next, 0.81)), None, "nominal", SCOPE);
        assert_eq!(
            candidate.cpu_forecast_selection,
            ForecastSelection::Candidate
        );
        assert_eq!(candidate.cpu_busy_5s, Some(1.0));
        let no_budget = EvaluationScope {
            may_probe: false,
            ..SCOPE
        };
        let budget = projector.project(3, next, Some((next, 0.81)), None, "nominal", no_budget);
        assert_eq!(
            budget.cpu_forecast_selection,
            ForecastSelection::BaselineBudget
        );
        assert_eq!(budget.cpu_busy_5s, Some(0.81));
        let build = EvaluationScope {
            workload: WorkloadMode::Build,
            ..SCOPE
        };
        let uncrossed = projector.project(4, next, Some((next, 0.81)), None, "nominal", build);
        assert_eq!(
            uncrossed.cpu_forecast_selection,
            ForecastSelection::BaselineWarmup
        );
        assert_eq!(uncrossed.cpu_context_pairs, 0);
    }

    #[test]
    fn unproven_trend_cannot_override_the_baseline() {
        let t = Instant::now();
        let mut projector = Projector::default();
        projector.project(1, t, Some((t, 0.75)), None, "nominal", SCOPE);
        let next = t + Duration::from_secs(1);
        let outlook = projector.project(2, next, Some((next, 0.81)), None, "nominal", SCOPE);
        assert_eq!(outlook.cpu_busy_5s, Some(0.81));
    }

    #[test]
    fn cached_input_cannot_shorten_the_five_second_horizon() {
        let t = Instant::now();
        let mut p = Projector::default();
        let mut cycle = 0;
        let mut step = |issued, acquired, value| {
            cycle += 1;
            p.project(
                cycle,
                t + Duration::from_secs(issued),
                Some((t + Duration::from_secs(acquired), value)),
                None,
                "nominal",
                SCOPE,
            )
        };
        step(0, 0, 0.30);
        assert_eq!(step(3, 1, 0.32).cpu_shadow_probes, 1);
        assert_eq!(step(6, 6, 0.42).cpu_forecasts_scored, 0);
        let end = step(8, 8, 0.46);
        assert_eq!(end.cpu_forecasts_scored, 1);
        assert!(end.cpu_forecast_mae_ema.unwrap() < 1e-9);
    }

    #[test]
    fn scores_a_frozen_forecast_against_the_same_future_as_persistence() {
        let t = Instant::now();
        let mut p = Projector::default();
        let mut cycle = 0;
        let mut tick = |seconds: u64, busy: f64| {
            cycle += 1;
            let now = t + Duration::from_secs(seconds);
            p.project(cycle, now, Some((now, busy)), None, "nominal", SCOPE)
        };
        tick(1, 0.4);
        let issued = tick(2, 0.45);
        assert_eq!(issued.cpu_forecasts_scored, 0);
        assert!(issued.cpu_forecast_mae_ema.is_none());
        assert_eq!(tick(6, 0.60).cpu_forecasts_scored, 0);
        let scored = tick(7, 0.70);
        assert_eq!(scored.cpu_forecasts_scored, 1);
        assert!(scored.cpu_forecast_mae_ema.unwrap() < 1e-9);
        assert!((scored.cpu_persistence_mae_ema.unwrap() - 0.25).abs() < 1e-9);
        assert_eq!(tick(7, 0.70).cpu_forecasts_scored, 1);
    }

    #[test]
    fn pressure_and_cpu_forecast_stay_separate_and_stale_is_not_zero() {
        let t = Instant::now();
        let mut projector = Projector::default();
        let first = projector.project(
            1,
            t,
            Some((t, 0.75)),
            Some((0.2, 0.3, 0.1)),
            "nominal",
            SCOPE,
        );
        assert_eq!(first.advice, KernelAdvice::NoAdditionalWork);
        assert_eq!(first.cpu_observed_busy, Some(0.75));
        assert_eq!(first.cpu_capability_revision, SCOPE.capability_revision);
        let next = t + Duration::from_secs(1);
        let cpu = Some((next, 0.91));
        let cpu_risk = projector.project(2, next, cpu, Some((0.2, 0.3, 0.1)), "nominal", SCOPE);
        assert_eq!(cpu_risk.advice, KernelAdvice::PreserveCpuHeadroom);
        let memory_risk = projector.project(3, next, cpu, Some((0.8, 0.86, 0.2)), "nominal", SCOPE);
        assert_eq!(memory_risk.advice, KernelAdvice::PreserveMemoryHeadroom);
        assert_eq!(memory_risk.cpu_busy_5s, cpu_risk.cpu_busy_5s);
        let stale = projector.project(
            4,
            next + Duration::from_secs(4),
            cpu,
            Some((f64::NAN, -1.0, 2.0)),
            "unknown",
            SCOPE,
        );
        assert_eq!(stale.advice, KernelAdvice::InsufficientSignals);
        assert_eq!(stale.cpu_observed_busy, None);
        assert_eq!(
            (stale.cpu_busy_5s, stale.pressure_5s, stale.oom_risk_30s),
            (None, None, None)
        );
        assert_eq!(
            projector
                .project(5, next, None, None, "serious", SCOPE)
                .advice,
            KernelAdvice::DeferOptionalForThermal
        );
    }

    #[test]
    fn direct_cpu_scope_excludes_nonfinite_and_preissued_future_data() {
        let t = Instant::now();
        let mut projector = Projector::default();
        let absent = projector.project(
            1,
            t,
            Some((t + Duration::from_secs(1), 0.96)),
            None,
            "nominal",
            SCOPE,
        );
        assert_eq!(absent.cpu_observed_busy, None);
        let dirty = projector.project(2, t, Some((t, f64::NAN)), None, "nominal", SCOPE);
        assert_eq!(dirty.cpu_observed_busy, None);
        assert_eq!(dirty.cpu_busy_5s, None);
        assert_eq!(dirty.cpu_capability_revision, 1);
        let good = projector.project(3, t, Some((t, 0.9)), None, "nominal", SCOPE);
        assert_eq!(good.cpu_observed_busy, Some(0.9));
        // Conflicting same-timestamp samples are rejected by the owning
        // predictor. The observational CPU field must reject them too.
        let conflicting = projector.project(4, t, Some((t, 0.5)), None, "nominal", SCOPE);
        assert_eq!(conflicting.cpu_observed_busy, None);
    }
}

//! # Daemon Holt-Winters Tick
//!
//! Seasonal pressure forecasting per-cycle tick extracted from main.rs (Wave 30).
//! [Fowler 2004] Strangler Fig — pure move, no semantic change.
//!
//! ## Responsibilities
//! - Accumulate pressure samples per cycle
//! - Feed hourly average to HoltWinters when the hour rolls over
//! - Use 1-hour-ahead forecast to proactively tighten overflow thresholds
//! - Cross-reference with UserProfile workload type for build-session multiplier
//!
//! ## Ordering invariant
//! Must run AFTER overflow_thresholds is computed (D-term PID) and signal_tick,
//! so the seasonal tightening stacks on top of the reactive adjustment.

#![allow(clippy::too_many_arguments)]

use apollo_engine::engine::daemon_state::SharedState;
use apollo_engine::engine::holt_winters::HoltWinters;
use apollo_engine::engine::lock_ext::LockRecover;
use apollo_engine::engine::overflow_guard::OverflowThresholds;

#[derive(Default)]
pub struct HourlyPressure {
    hour: Option<i64>,
    sum: f64,
    count: u64,
}

impl HourlyPressure {
    fn sample(&mut self, utc_hour: i64, pressure: f64) -> Option<(u8, f64)> {
        let mut closed = None;
        if self.hour != Some(utc_hour) {
            if let Some(old) = self.hour {
                if old < utc_hour && self.count > 0 {
                    closed = Some((old.rem_euclid(24) as u8, self.sum / self.count as f64));
                }
            }
            self.hour = Some(utc_hour);
            self.sum = 0.0;
            self.count = 0;
        }
        if pressure.is_finite() {
            self.sum += pressure;
            self.count += 1;
        }
        closed
    }
}

/// Apply Holt-Winters seasonal forecast: accumulate samples, observe on hour change,
/// and tighten overflow thresholds when next-hour pressure is predicted high.
///
/// # Parameters
/// - `memory_pressure` — current cycle memory pressure
/// - `utc_hour` — UTC hour since the Unix epoch
/// - `holt_winters` — mutable HoltWinters model (observe + forecast)
/// - `hourly_pressure` — current UTC hour's observations
/// - `state` — SharedState (reads UserProfile for workload-type multiplier)
/// - `overflow_thresholds` — mutable thresholds tightened by seasonal forecast
pub fn run_holt_winters_tick(
    memory_pressure: f64,
    utc_hour: i64,
    holt_winters: &mut HoltWinters,
    hourly_pressure: &mut HourlyPressure,
    state: &SharedState,
    overflow_thresholds: &mut OverflowThresholds,
) {
    let hour_of_day = utc_hour.rem_euclid(24) as u8;
    if let Some((old_hour, mean)) = hourly_pressure.sample(utc_hour, memory_pressure) {
        holt_winters.observe(old_hour, mean);
    }

    let (forecast_1h, confidence) = holt_winters.forecast(hour_of_day, 1);
    if confidence > 0.3 && forecast_1h > 0.75 {
        let hw_adjustment = (forecast_1h - 0.75) * confidence * 0.10;
        let hw_adjustment = hw_adjustment.min(0.04);

        let next_hour = (hour_of_day + 1) % 24;
        let next_workload = state
            .policy
            .lock_recover()
            .adaptive_governor
            .user_profile
            .likely_workload_at_hour(next_hour);
        let workload_multiplier = match next_workload {
            apollo_engine::engine::user_profile::WorkloadType::Coding => 1.5,
            apollo_engine::engine::user_profile::WorkloadType::VideoEdit => 1.3,
            _ => 1.0,
        };

        let final_adjustment = (hw_adjustment * workload_multiplier).min(0.06);
        overflow_thresholds.tighten(final_adjustment);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closing_an_hour_never_includes_the_first_sample_of_the_next() {
        let mut p = HourlyPressure::default();
        assert_eq!(p.sample(23, 0.25), None);
        assert_eq!(p.sample(23, 0.5), None);
        assert_eq!(p.sample(24, 1.0), Some((23, 0.375)));
        assert_eq!(p.sample(48, 0.0), Some((0, 1.0)));
        assert_eq!(p.sample(49, f64::NAN), Some((0, 0.0)));
        assert_eq!(p.sample(50, 0.75), None);
        assert_eq!(p.sample(49, 0.5), None);
        assert_eq!(p.sample(50, 0.1), Some((1, 0.5)));
    }
}

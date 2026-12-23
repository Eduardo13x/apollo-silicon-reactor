//! Bounded comparison of advisory forecasts on prospective, matched outcomes.
use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};

const BLOCK_PAIRS: u8 = 8;
const MIN_WINS: u8 = 6;
const MARGIN: f64 = 0.02;
const MAX_AGE: Duration = Duration::from_secs(300);

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ForecastSelection {
    #[default]
    Unavailable,
    BaselineWarmup,
    BaselineParked,
    BaselineBudget,
    Candidate,
}

/// Additive absolute losses allow comparing any two snapshots without
/// subtracting rounded averages. Only count choices that changed the estimate.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct SelectionAudit {
    pub pairs: u64,
    pub changed: u64,
    pub wins: u64,
    pub losses: u64,
    pub baseline_error: f64,
    pub changed_baseline_error: f64,
    pub changed_pick_error: f64,
}

impl SelectionAudit {
    pub fn record(&mut self, baseline: f64, pick: f64, actual: f64) {
        if ![baseline, pick, actual]
            .iter()
            .all(|v| v.is_finite() && *v >= 0.0)
        {
            return;
        }
        let base = (baseline - actual).abs();
        let error = (pick - actual).abs();
        self.pairs = self.pairs.saturating_add(1);
        self.baseline_error += base;
        if pick != baseline {
            self.changed = self.changed.saturating_add(1);
            self.changed_baseline_error += base;
            self.changed_pick_error += error;
            self.wins = self.wins.saturating_add(u64::from(error < base));
            self.losses = self.losses.saturating_add(u64::from(error > base));
        }
    }
}

#[derive(Clone, Default)]
pub struct PairedForecastGate {
    block_pairs: u8,
    wins: u8,
    losses: u8,
    advantage: f64,
    block_scale: f64,
    winning_blocks: u8,
    nonwinning_blocks: u8,
    trusted: bool,
    parked: bool,
    last_label: Option<Instant>,
    matched: u64,
    generation: u64,
}

impl PairedForecastGate {
    pub fn expire(&mut self, now: Instant) {
        if self
            .last_label
            .is_some_and(|at| now.saturating_duration_since(at) > MAX_AGE)
        {
            let generation = self.generation.saturating_add(u64::from(self.trusted));
            *self = Self {
                generation,
                parked: self.parked || self.trusted,
                ..Self::default()
            };
        }
    }

    pub fn record_errors(&mut self, at: Instant, baseline: f64, candidate: f64) -> bool {
        self.record_scaled(at, baseline, candidate, 1.0)
    }

    /// Rates are not fractions. Use relative margins for individual votes but
    /// sum the original errors so six tiny wins cannot mask a large regression.
    pub fn record_rate_errors(&mut self, at: Instant, baseline: f64, candidate: f64) -> bool {
        let scale = baseline.max(candidate).max(1.0);
        self.record_scaled(at, baseline, candidate, scale)
    }

    fn record_scaled(&mut self, at: Instant, baseline: f64, candidate: f64, scale: f64) -> bool {
        if !(0.0..=scale).contains(&baseline)
            || !(0.0..=scale).contains(&candidate)
            || scale > f64::MAX / (2.0 * f64::from(BLOCK_PAIRS))
            || self.last_label.is_some_and(|last| at <= last)
        {
            return false;
        }
        self.expire(at);
        self.last_label = Some(at);
        self.matched = self.matched.saturating_add(1);
        let advantage = baseline - candidate;
        self.block_pairs += 1;
        self.wins += u8::from(advantage >= MARGIN * scale);
        self.losses += u8::from(advantage <= -MARGIN * scale);
        self.advantage += advantage;
        self.block_scale += scale;
        if self.block_pairs == BLOCK_PAIRS {
            let mean = self.advantage / self.block_scale;
            let wins = self.wins >= MIN_WINS && mean >= MARGIN;
            let loses = self.losses >= MIN_WINS && mean <= -MARGIN;
            if wins {
                self.winning_blocks = self.winning_blocks.saturating_add(1);
                self.nonwinning_blocks = 0;
                if self.winning_blocks >= 2 && !self.trusted {
                    self.trusted = true;
                    self.parked = false;
                    self.generation = self.generation.saturating_add(1);
                }
            } else {
                self.winning_blocks = 0;
                self.nonwinning_blocks = self.nonwinning_blocks.saturating_add(1);
                if loses || self.nonwinning_blocks >= 2 {
                    self.generation = self.generation.saturating_add(u64::from(self.trusted));
                    self.trusted = false;
                    self.parked = true;
                }
            }
            self.block_pairs = 0;
            self.wins = 0;
            self.losses = 0;
            self.advantage = 0.0;
            self.block_scale = 0.0;
        }
        true
    }

    pub fn selection(&self, allowed: bool) -> ForecastSelection {
        if !allowed {
            ForecastSelection::BaselineBudget
        } else if self.trusted {
            ForecastSelection::Candidate
        } else if self.parked {
            ForecastSelection::BaselineParked
        } else {
            ForecastSelection::BaselineWarmup
        }
    }

    pub fn matched(&self) -> u64 {
        self.matched
    }
    pub fn generation(&self) -> u64 {
        self.generation
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audit_counts_only_actual_departures_from_persistence() {
        let mut a = SelectionAudit::default();
        a.record(0.0, f64::NAN, 1.0);
        a.record(0.0, 0.0, 1.0);
        a.record(1.0, 2.0, 2.0);
        a.record(1.0, 2.0, 1.0);
        a.record(1.0, 3.0, 2.0);
        assert_eq!((a.pairs, a.changed, a.wins, a.losses), (4, 3, 1, 1));
        assert_eq!(a.baseline_error, 3.0);
        assert_eq!(a.changed_baseline_error, 2.0);
        assert_eq!(a.changed_pick_error, 2.0);
    }

    #[test]
    fn promotion_rollback_and_recovery_use_distinct_windows() {
        let start = Instant::now();
        let mut gate = PairedForecastGate::default();
        for n in 0..15 {
            assert!(gate.record_errors(start + Duration::from_secs(n), 0.2, 0.1));
        }
        assert_eq!(gate.selection(true), ForecastSelection::BaselineWarmup);
        assert!(!gate.record_errors(start + Duration::from_secs(14), 0.2, 0.1));
        assert!(gate.record_errors(start + Duration::from_secs(15), 0.2, 0.1));
        assert_eq!(gate.selection(true), ForecastSelection::Candidate);
        assert_eq!(gate.selection(false), ForecastSelection::BaselineBudget);
        for n in 16..24 {
            gate.record_errors(start + Duration::from_secs(n), 0.1, 0.2);
        }
        assert_eq!(gate.selection(true), ForecastSelection::BaselineParked);
        for n in 24..40 {
            gate.record_errors(start + Duration::from_secs(n), 0.2, 0.1);
        }
        assert_eq!(gate.selection(true), ForecastSelection::Candidate);
        assert_eq!(gate.generation(), 3);
        gate.expire(start + Duration::from_secs(341));
        assert_eq!(gate.selection(true), ForecastSelection::BaselineParked);
        assert_eq!(gate.matched(), 0);
    }

    #[test]
    fn rate_votes_preserve_magnitude_and_reject_nonfinite_inputs() {
        let start = Instant::now();
        let mut gate = PairedForecastGate::default();
        assert!(!gate.record_rate_errors(start, f64::INFINITY, 1.0));
        assert!(!gate.record_rate_errors(start, 1.0, f64::NAN));
        assert!(!gate.record_rate_errors(start, 1.0, -1.0));
        for n in 0..16 {
            let loss = if n % 8 == 7 { 1_000_000.0 } else { 0.0 };
            assert!(gate.record_rate_errors(start + Duration::from_secs(n), 4096.0, loss));
        }
        assert_eq!(gate.selection(true), ForecastSelection::BaselineParked);
        for n in 16..32 {
            assert!(gate.record_rate_errors(start + Duration::from_secs(n), 8192.0, 4096.0));
        }
        assert_eq!(gate.selection(true), ForecastSelection::Candidate);
    }

    #[test]
    fn draws_and_nonfinite_losses_do_not_earn_authority() {
        let start = Instant::now();
        let mut gate = PairedForecastGate::default();
        assert!(!gate.record_errors(start, f64::NAN, 0.1));
        for n in 0..16 {
            gate.record_errors(start + Duration::from_secs(n), 0.1, 0.1);
        }
        assert_eq!(gate.selection(true), ForecastSelection::BaselineParked);
        assert_eq!(gate.generation(), 0);
    }
}

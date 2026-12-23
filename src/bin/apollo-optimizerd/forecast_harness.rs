//! Prequential evaluation: predict first, grade against a later, independent
//! physical reading. One outstanding forecast per horizon, no intervention credit.
use apollo_engine::engine::cognitive_contract::CognitiveIdentity;
use apollo_engine::engine::model_calibration::expert_memory::Trial;
use apollo_engine::engine::model_calibration::paired_forecast::{
    ForecastSelection, PairedForecastGate,
};
use apollo_engine::engine::types::PressureForecastSkill;
use apollo_engine::engine::workload_classifier::WorkloadMode;
use std::time::{Duration, Instant};

const TOLERANCE: Duration = Duration::from_secs(2);
const MAX_SKILL_AGE: Duration = Duration::from_secs(180);
const MIN_PAIRS: u64 = 8;

#[derive(Clone, Copy)]
pub struct Forecast {
    pub trial: Option<Trial>,
    pub mode: WorkloadMode,
    pub identity: CognitiveIdentity,
    pub cycle: u64,
    pub issued_at: Instant,
    pub physical: (Instant, u64, f64),
    pub predicted: [f64; 2],
    pub allow_candidate: bool,
}

impl Forecast {
    fn valid(&self) -> bool {
        let (at, sequence, pressure) = self.physical;
        let world = self.identity.world;
        self.cycle != 0
            && !world.sleeping
            && !world.kill_switch
            && CognitiveIdentity::try_new(world, self.identity.generation).is_ok()
            && sequence > 0
            && self
                .issued_at
                .checked_duration_since(at)
                .is_some_and(|age| age <= TOLERANCE)
            && (0.0..=1.0).contains(&pressure)
            && self.predicted.iter().all(|v| (0.0..=1.0).contains(v))
    }

    fn adjacent(&self, old: &Self) -> bool {
        old.cycle.checked_add(1) == Some(self.cycle)
            && self.issued_at > old.issued_at
            && self.mode == old.mode
            && self.identity.generation == old.identity.generation
            && old
                .identity
                .world
                .shares_authority_with(self.identity.world)
            && self.identity.world.revision > old.identity.world.revision
    }

    fn follows(&self, old: &Self) -> bool {
        self.adjacent(old) && self.physical.0 > old.physical.0 && self.physical.1 > old.physical.1
    }

    fn value(&self, index: usize, selection: ForecastSelection) -> f64 {
        if selection == ForecastSelection::Candidate {
            if index == 0 {
                if let Some(t) = self.trial {
                    return t.pick;
                }
            }
            self.predicted[index]
        } else {
            self.physical.2
        }
    }
}

#[derive(Clone, Copy)]
enum Censor {
    Unavailable,
    Discontinuity,
    InterventionOrUnknown,
    Late,
}

#[derive(Clone, Copy)]
struct Pending {
    trial: Option<Trial>,
    picked: f64,
    issued: Instant,
    prediction: f64,
    baseline: f64,
    selection: ForecastSelection,
    eligible_throughout: bool,
}

#[derive(Default)]
struct Track {
    open: Option<Pending>,
    gate: PairedForecastGate,
    status: PressureForecastSkill,
    last_label: Option<Instant>,
    excess_ema: f64,
}

impl Track {
    fn restrict_budget(&mut self) {
        self.reset_skill();
        if let Some(open) = &mut self.open {
            open.eligible_throughout = false;
        }
    }

    fn censor(&mut self, why: Censor) {
        if self.open.take().is_some() {
            self.status.censored = self.status.censored.saturating_add(1);
            let counter = match why {
                Censor::Unavailable => &mut self.status.censored_unavailable,
                Censor::Discontinuity => &mut self.status.censored_discontinuity,
                Censor::InterventionOrUnknown => &mut self.status.censored_intervention_or_unknown,
                Censor::Late => &mut self.status.censored_late,
            };
            *counter = counter.saturating_add(1);
        }
        self.status.pending = false;
        self.status.selection = ForecastSelection::Unavailable;
    }

    fn reset_skill(&mut self) {
        self.gate = PairedForecastGate::default();
        self.last_label = None;
        self.excess_ema = 0.0;
        self.status.local_pairs = 0;
        self.status.advisory_discount = 0.0;
    }

    fn advance(
        &mut self,
        frame: Forecast,
        index: usize,
        horizon: Duration,
        selection: ForecastSelection,
    ) {
        let (at, _, actual) = frame.physical;
        if self
            .last_label
            .is_some_and(|t| at.saturating_duration_since(t) > MAX_SKILL_AGE)
        {
            self.reset_skill();
        }
        if !frame.allow_candidate {
            // A budget-limited period is still observable, but cannot certify
            // a challenger for a later interactive period.
            self.restrict_budget();
        }
        if let Some(open) = self.open {
            let elapsed = at.saturating_duration_since(open.issued);
            if at <= open.issued || elapsed < horizon {
                return;
            }
            if elapsed > horizon + TOLERANCE {
                self.censor(Censor::Late);
            } else {
                self.open = None;
                let model = (open.prediction - actual).abs();
                let reference = (open.baseline - actual).abs();
                if open.eligible_throughout {
                    self.gate.record_errors(at, reference, model);
                }
                let stats = &mut self.status;
                let picked = open.picked;
                stats.selection_audit.record(open.baseline, picked, actual);
                stats.resolved = stats.resolved.saturating_add(1);
                let n = stats.resolved as f64;
                let mean =
                    |old: Option<f64>, sample: f64| old.map_or(sample, |m| m + (sample - m) / n);
                stats.model_mae = Some(mean(stats.model_mae, model));
                stats.persistence_mae = Some(mean(stats.persistence_mae, reference));
                let selected = if open.selection == ForecastSelection::Candidate {
                    stats.selected_model_pairs = stats.selected_model_pairs.saturating_add(1);
                    (picked - actual).abs()
                } else {
                    reference
                };
                stats.selected_mae = Some(mean(stats.selected_mae, selected));
                if open.eligible_throughout {
                    stats.local_pairs = self.gate.matched();
                    let alpha = 1.0 / stats.local_pairs.clamp(1, 16) as f64;
                    self.excess_ema += alpha * (model - reference - self.excess_ema);
                }
                // A losing forecaster can only lose advisory weight. A win
                // restores its original weight, never grants new authority.
                stats.advisory_discount = if stats.local_pairs >= MIN_PAIRS {
                    self.excess_ema.clamp(0.0, 0.15)
                } else {
                    0.0
                };
                self.last_label = Some(at);
            }
        }
        self.open = Some(Pending {
            picked: frame.value(index, selection),
            trial: if index == 0 { frame.trial } else { None },
            issued: frame.issued_at,
            prediction: frame.predicted[index],
            baseline: actual,
            selection,
            eligible_throughout: frame.allow_candidate,
        });
        self.status.selection = selection;
        self.status.issued = self.status.issued.saturating_add(1);
        self.status.pending = true;
    }
}

#[derive(Default)]
pub struct ForecastHarness {
    pub settled: Option<(Trial, Instant, f64, bool)>,
    previous: Option<Forecast>,
    // Preserve the receipt watermark across missing cycles but not sleep.
    watermark: Option<(Instant, u64)>,
    tracks: [Track; 2],
}

impl ForecastHarness {
    pub fn status(&self) -> [PressureForecastSkill; 2] {
        [self.tracks[0].status, self.tracks[1].status]
    }

    pub fn reset(&mut self) {
        self.watermark = None;
        self.invalidate_scope();
    }

    pub fn invalidate_scope(&mut self) {
        self.settled = None;
        self.invalidate(Censor::Discontinuity);
    }

    fn invalidate(&mut self, why: Censor) {
        self.previous = None;
        for track in &mut self.tracks {
            track.censor(why);
            track.reset_skill();
        }
    }

    fn choices(&self, frame: Forecast) -> Option<[ForecastSelection; 2]> {
        if !frame.valid()
            || self
                .watermark
                .is_some_and(|(at, seq)| frame.physical.0 <= at || frame.physical.1 <= seq)
        {
            return None;
        }
        let same = self.previous.is_some_and(|old| frame.follows(&old));
        Some(std::array::from_fn(|i| {
            let track = &self.tracks[i];
            if !frame.allow_candidate {
                ForecastSelection::BaselineBudget
            } else if same
                && track
                    .last_label
                    .is_some_and(|t| frame.issued_at.saturating_duration_since(t) <= MAX_SKILL_AGE)
            {
                track.gate.selection(true)
            } else {
                ForecastSelection::BaselineWarmup
            }
        }))
    }

    /// Descriptive only. Neither pressure protection nor the OOM guard uses
    /// these estimates. Choice always precedes settlement of the current frame.
    pub fn descriptive(&self, frame: Option<Forecast>) -> Option<[f64; 2]> {
        let frame = frame?;
        let choices = self.choices(frame)?;
        Some(std::array::from_fn(|i| frame.value(i, choices[i])))
    }

    pub fn discounts(&self, frame: Option<Forecast>) -> [f64; 2] {
        let Some((next, old)) = frame.zip(self.previous) else {
            return [0.0; 2];
        };
        if !next.allow_candidate || !next.valid() || !next.follows(&old) {
            return [0.0; 2];
        }
        std::array::from_fn(|i| {
            let track = &self.tracks[i];
            if track
                .last_label
                .is_some_and(|t| next.issued_at.saturating_duration_since(t) <= MAX_SKILL_AGE)
            {
                track.status.advisory_discount
            } else {
                0.0
            }
        })
    }

    /// Only called once the full receipt batch, including restores, is known.
    pub fn close_cycle(&mut self, frame: Option<Forecast>, clean: bool) {
        self.settled = None;
        let Some(frame) = frame.filter(Forecast::valid) else {
            self.invalidate(Censor::Unavailable);
            return;
        };
        if self
            .previous
            .is_some_and(|old| frame.adjacent(&old) && frame.physical == old.physical)
        {
            // The VM collector and the loop have independent clocks. Seeing
            // the same fresh acquisition is neither a new label nor a gap.
            self.previous = Some(frame);
            for track in &mut self.tracks {
                if !clean {
                    track.censor(Censor::InterventionOrUnknown);
                    track.reset_skill();
                } else if !frame.allow_candidate {
                    track.restrict_budget();
                }
            }
            return;
        }
        let Some(choices) = self.choices(frame) else {
            self.invalidate(Censor::Discontinuity);
            return;
        };
        if self.previous.is_some_and(|old| !frame.follows(&old)) {
            self.invalidate(Censor::Discontinuity);
        }
        self.watermark = Some((frame.physical.0, frame.physical.1));
        self.previous = Some(frame);
        for (i, seconds) in [5, 30].into_iter().enumerate() {
            if clean {
                let prev = self.tracks[i].open;
                let before = self.tracks[i].status.resolved;
                self.tracks[i].advance(frame, i, Duration::from_secs(seconds), choices[i]);
                if i == 0 && frame.allow_candidate && self.tracks[i].status.resolved > before {
                    self.settled = prev.filter(|p| p.eligible_throughout).and_then(|p| {
                        Some((
                            p.trial?,
                            frame.physical.0,
                            frame.physical.2,
                            p.selection == ForecastSelection::Candidate,
                        ))
                    });
                }
            } else {
                self.tracks[i].censor(Censor::InterventionOrUnknown);
                self.tracks[i].reset_skill();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use apollo_engine::engine::{rsi::GenerationId, world_state::WorldIdentity};

    fn frame(start: Instant, n: u64, actual: f64, prediction: f64) -> Forecast {
        let at = start + Duration::from_secs(n);
        Forecast {
            trial: None,
            mode: WorkloadMode::Idle,
            identity: CognitiveIdentity::try_new(
                WorldIdentity {
                    daemon_epoch: 1,
                    revision: n + 1,
                    capability_revision: 1,
                    ..Default::default()
                },
                GenerationId(0),
            )
            .unwrap(),
            cycle: n + 1,
            issued_at: at,
            physical: (at, n + 1, actual),
            predicted: [prediction; 2],
            allow_candidate: true,
        }
    }

    #[test]
    fn expert_receipt_requires_a_clean_same_mode_window_and_is_not_replayed() {
        use apollo_engine::engine::{
            installation_identity::InstallationId,
            model_calibration::expert_memory::{Origin, Pool, Signals},
            telemetry_medallion::HardwareRegime,
        };
        let start = Instant::now();
        let mut pool = Pool::default();
        pool.bind(Origin {
            installation: InstallationId(1),
            hardware: HardwareRegime {
                p_core_count: 4,
                e_core_count: 4,
                ram_gib: 8,
            },
            generation: 0,
        });
        for case in 0..4 {
            let mut h = ForecastHarness::default();
            for n in 0..=5 {
                let mut f = frame(start, n, 0.2, 0.3);
                if case == 1 && n == 2 {
                    f.mode = WorkloadMode::Build;
                }
                if case == 2 && n == 2 {
                    f.allow_candidate = false;
                }
                f.trial = pool.propose(f.issued_at, f.mode, 0.2, 0.3, Signals::default());
                h.close_cycle(Some(f), !(case == 3 && n == 2));
            }
            assert_eq!(h.settled.is_some(), case == 0);
            h.close_cycle(None, true);
            assert!(h.settled.is_none());
        }
    }

    #[test]
    fn independent_horizons_and_bounded_discount() {
        let start = Instant::now();
        let mut h = ForecastHarness::default();
        for n in 0..=40 {
            h.close_cycle(Some(frame(start, n, 0.2, 0.9)), true);
        }
        let [short, long] = h.status();
        assert_eq!(short.resolved, 8);
        assert_eq!(long.resolved, 1);
        assert_eq!(short.advisory_discount, 0.15);
        assert_eq!(long.advisory_discount, 0.0);
        assert_eq!(short.persistence_mae, Some(0.0));
        // The unclamped EMA retains the full excess error. Recovery must
        // accumulate enough independent five-second labels to leave saturation.
        for n in 41..=150 {
            h.close_cycle(Some(frame(start, n, 0.2, 0.2)), true);
        }
        assert_eq!(h.status()[0].advisory_discount, 0.15);
        for n in 151..=200 {
            h.close_cycle(Some(frame(start, n, 0.2, 0.2)), true);
        }
        assert!(h.status()[0].advisory_discount < 0.15);
        assert!(h.status()[0].advisory_discount > 0.0);
    }

    #[test]
    fn intervention_censors_and_clears_local_skill() {
        let start = Instant::now();
        let mut h = ForecastHarness::default();
        for n in 0..=40 {
            h.close_cycle(Some(frame(start, n, 0.2, 0.9)), true);
        }
        h.close_cycle(Some(frame(start, 41, 0.2, 0.9)), false);
        for status in h.status() {
            assert!(!status.pending);
            assert_eq!(status.local_pairs, 0);
            assert_eq!(status.advisory_discount, 0.0);
            assert_eq!(status.issued, status.resolved + status.censored);
        }
    }

    #[test]
    fn fresh_cached_reads_bridge_the_window_but_do_not_issue_or_score() {
        let start = Instant::now();
        let mut h = ForecastHarness::default();
        let mut cached = frame(start, 0, 0.2, 0.9);
        for n in 0..=6 {
            let mut f = frame(start, n, 0.2, 0.9);
            if n % 2 == 0 {
                cached = f;
            } else {
                f.physical = cached.physical;
                assert_eq!(h.descriptive(Some(f)), None);
            }
            h.close_cycle(Some(f), true);
        }
        assert_eq!(h.status()[0].issued, 2);
        assert_eq!(h.status()[0].resolved, 1);
        assert_eq!(h.status()[0].censored, 0);
        let mut interrupted = frame(start, 7, 0.2, 0.9);
        interrupted.physical = cached.physical;
        h.close_cycle(Some(interrupted), false);
        assert_eq!(h.status()[0].censored_intervention_or_unknown, 1);
        assert!(!h.status()[0].pending);
    }

    #[test]
    fn duplicate_and_world_change_cannot_resolve_old_forecast() {
        let start = Instant::now();
        let mut h = ForecastHarness::default();
        let first = frame(start, 0, 0.2, 0.9);
        h.close_cycle(Some(first), true);
        h.close_cycle(Some(first), true);
        assert_eq!(h.status()[0].issued, 1);
        assert_eq!(h.status()[0].censored, 1);
        let mut changed = frame(start, 1, 0.2, 0.9);
        changed.identity.world.workload_id = 7;
        h.close_cycle(Some(changed), true);
        assert_eq!(h.status()[0].resolved, 0);
        assert_eq!(h.status()[0].issued, 2);
    }

    #[test]
    fn selection_is_frozen_before_the_label_and_does_not_leak_into_other_horizons() {
        let start = Instant::now();
        let mut h = ForecastHarness::default();
        let make = |n| {
            let actual = if (n / 5) % 2 == 0 { 0.2 } else { 0.8 };
            frame(start, n, actual, 1.0 - actual)
        };
        for n in 0..=80 {
            let f = make(n);
            assert_eq!(h.descriptive(Some(f)), Some([f.physical.2; 2]));
            h.close_cycle(Some(f), true);
        }
        // Pair 16 is not known when the next prediction is issued at t=80.
        let f = make(81);
        assert_eq!(h.descriptive(Some(f)), Some([f.predicted[0], f.physical.2]));
        for n in 81..=90 {
            h.close_cycle(Some(make(n)), true);
        }
        let [a, b] = h.status();
        assert_eq!(a.selected_model_pairs, 1);
        assert_eq!(b.selected_model_pairs, 0);
        assert!(a.selected_mae.unwrap() < a.persistence_mae.unwrap());
        let mut paused = make(91);
        paused.allow_candidate = false;
        assert_eq!(h.descriptive(Some(paused)), Some([paused.physical.2; 2]));
        h.close_cycle(Some(paused), true);
        assert_eq!(
            h.descriptive(Some(make(92))),
            Some([make(92).physical.2; 2])
        );
    }

    #[test]
    fn invalid_readings_cannot_resolve_or_start_windows() {
        let start = Instant::now();
        let good = frame(start, 0, 0.2, 0.7);
        let mut future = frame(start, 1, 0.2, 0.7);
        future.physical.0 += Duration::from_secs(1);
        let mut stale = frame(start, 4, 0.2, 0.7);
        stale.physical.0 = start;
        for bad in [
            future,
            stale,
            frame(start, 1, f64::NAN, 0.2),
            frame(start, 1, 0.3, 2.0),
        ] {
            let mut h = ForecastHarness::default();
            h.close_cycle(Some(good), true);
            assert!(h.descriptive(Some(bad)).is_none());
            h.close_cycle(Some(bad), true);
            for track in h.status() {
                assert_eq!(
                    (track.issued, track.resolved, track.censored_unavailable),
                    (1, 0, 1)
                );
                assert_eq!(track.selection, ForecastSelection::Unavailable);
            }
        }
    }

    #[test]
    fn challenger_withdraws_on_reversal_and_never_crosses_generations() {
        let start = Instant::now();
        let mut h = ForecastHarness::default();
        for n in 0..=80 {
            let actual = if (n / 5) % 2 == 0 { 0.2 } else { 0.8 };
            h.close_cycle(Some(frame(start, n, actual, 1.0 - actual)), true);
        }
        let f = frame(start, 81, 0.2, 0.8);
        let mut other = f;
        other.identity.generation = GenerationId(1);
        assert_eq!(h.descriptive(Some(other)), Some([0.2; 2]));
        assert_eq!(h.descriptive(Some(f)), Some([0.8, 0.2]));
        for n in 81..=120 {
            h.close_cycle(Some(frame(start, n, 0.2, 0.8)), true);
        }
        assert_eq!(
            h.descriptive(Some(frame(start, 121, 0.2, 0.8))),
            Some([0.2; 2])
        );
    }

    #[test]
    fn passive_labels_can_measure_but_never_promote() {
        let start = Instant::now();
        let mut h = ForecastHarness::default();
        for n in 0..=90 {
            let actual = if (n / 5) % 2 == 0 { 0.2 } else { 0.8 };
            let mut f = frame(start, n, actual, 1.0 - actual);
            f.allow_candidate = false;
            h.close_cycle(Some(f), true);
        }
        let stats = h.status()[0];
        assert_eq!(stats.resolved, 18);
        assert_eq!(stats.selected_mae, stats.persistence_mae);
        assert_eq!(stats.local_pairs, 0);
        assert_eq!(stats.selection, ForecastSelection::BaselineBudget);
    }

    #[test]
    fn censor_counts_conserve_windows_even_with_missing_duplicate_and_late_labels() {
        let start = Instant::now();
        let mut h = ForecastHarness::default();
        let make = |n| frame(start, n, 0.2, 0.9);
        h.close_cycle(Some(make(0)), true);
        h.close_cycle(None, true);
        assert!(h.descriptive(Some(make(0))).is_none());
        h.close_cycle(Some(make(0)), true);
        h.close_cycle(Some(make(1)), true);
        let mut late = make(9);
        late.cycle = 3;
        h.close_cycle(Some(late), true);
        let mut next = make(10);
        next.cycle = 4;
        h.close_cycle(Some(next), false);
        h.close_cycle(Some(make(11)), true);
        h.close_cycle(Some(make(11)), true);
        let [short, long] = h.status();
        assert_eq!(short.censored_late, 1);
        assert_eq!(long.censored_late, 0);
        for s in [short, long] {
            assert_eq!(s.censored_unavailable, 1);
            assert_eq!(s.censored_intervention_or_unknown, 1);
            assert_eq!(s.censored_discontinuity, 1);
            assert_eq!(s.censored, 3 + s.censored_late);
            assert_eq!(s.issued, s.censored);
            assert!(s.selected_mae.is_none());
        }
    }

    #[test]
    fn better_than_persistence_never_grants_authority() {
        let start = Instant::now();
        let mut h = ForecastHarness::default();
        for n in 0..=50 {
            let actual = if (n / 5) % 2 == 0 { 0.2 } else { 0.8 };
            h.close_cycle(Some(frame(start, n, actual, 1.0 - actual)), true);
        }
        let status = h.status()[0];
        assert!(status.model_mae.unwrap() < status.persistence_mae.unwrap());
        assert_eq!(status.advisory_discount, 0.0);
    }
}

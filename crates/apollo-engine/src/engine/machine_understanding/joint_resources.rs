//! Prequential *technical* co-observation of Source1 process RSS and Source6
//! host pressure. This is diagnostic, NEVER an independent human task, a
//! causal no-action experiment, net utility, permission, RSI or Core action.
//! The owner supplies pairs only after exact Direct fact/permit validation.

use serde::{Deserialize, Serialize};

use super::types::{EntityId, UnderstandingIdentity, WorkloadClass};

const TARGET_NS: u64 = 2_400_000_000;
const TOLERANCE_NS: u64 = 400_000_000;
const TTL_NS: u64 = 5_000_000_000;
const TRAIN: u16 = 8;
const HOLDOUT: u16 = 8;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct JointResourcePair {
    pub identity: UnderstandingIdentity,
    pub workload: WorkloadClass,
    pub process: EntityId,
    pub process_generation: u64,
    pub pressure_generation: u64,
    pub process_sequence: u64,
    pub pressure_sequence: u64,
    pub observed_ns: u64,
    pub rss_bytes: u64,
    pub pressure: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum JointResourceCensor {
    MissingFuturePair,
    OptionalWorkBlocked,
    ContextChanged,
    SourceChanged,
    ProcessChanged,
}

impl JointResourceCensor {
    pub fn label(self) -> &'static str {
        match self {
            Self::MissingFuturePair => "missing-future-pair",
            Self::OptionalWorkBlocked => "optional-work-blocked",
            Self::ContextChanged => "context-changed",
            Self::SourceChanged => "source-changed",
            Self::ProcessChanged => "process-changed",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct JointResourceEvidence {
    /// Starts are actual newly issued technical cohorts, not task attempts.
    pub cohorts_started: u64,
    pub pair_count: u16,
    pub training_resolved: u16,
    pub heldout_scored: u16,
    pub censored: u16,
    pub retired_cohorts: u64,
    /// Historical negative outcomes; never used to authorize a live cohort.
    pub historical_censored: u64,
    pub last_censor: Option<JointResourceCensor>,
    /// Descriptive, bounded-accounting totals across retired experiment scopes.
    /// These counts do NOT carry live identity, permit, predictor or authority.
    pub historical_completed: u64,
    pub historical_rss_model_worse: u64,
    pub historical_pressure_model_worse: u64,
    pub live: bool,
    pub source_1_and_6_direct: bool,
    /// Descriptive paired MAE is exposed ONLY after all 8 reserved heldout
    /// outcomes. Partial holdout outcomes cannot be cherry-picked.
    pub rss_model_mae_bytes: Option<f64>,
    pub rss_persistence_mae_bytes: Option<f64>,
    pub pressure_model_mae_fraction: Option<f64>,
    pub pressure_persistence_mae_fraction: Option<f64>,
    pub independent_task_verified: bool,
    pub causal_proof: bool,
    pub net_benefit_verified: bool,
    pub core_authority: bool,
}

#[derive(Debug, Clone, Copy)]
struct Pending {
    issued_ns: u64,
    target_ns: u64,
    prior_process_sequence: u64,
    prior_pressure_sequence: u64,
    model_rss: f64,
    baseline_rss: f64,
    model_pressure: f64,
    baseline_pressure: f64,
}

/// Read-only scheduling hint for the one already-issued future observation.
#[derive(Debug, Clone, Copy)]
pub struct JointResourceSampleWindow {
    pub process: EntityId,
    target_ns: u64,
}

impl JointResourceSampleWindow {
    pub fn target_ns(self) -> u64 {
        self.target_ns
    }

    /// First physically admissible acquisition time for this frozen future
    /// outcome. Owner scheduling may use this boundary, never change it.
    pub fn earliest_ns(self) -> u64 {
        self.target_ns.saturating_sub(TOLERANCE_NS)
    }

    pub fn contains(self, now_ns: u64) -> bool {
        self.target_ns.abs_diff(now_ns) <= TOLERANCE_NS
    }

    /// Remaining time before the original prospective window closes. This is
    /// a wakeup limit, not a renewal of the issued horizon or sensor TTL.
    pub fn remaining_window_ns(self, now_ns: u64) -> Option<u64> {
        self.target_ns
            .checked_add(TOLERANCE_NS)?
            .checked_sub(now_ns)
            .filter(|left| *left > 0)
    }
}

#[derive(Debug, Clone, Copy)]
struct PairScope {
    identity: UnderstandingIdentity,
    workload: WorkloadClass,
    process: EntityId,
    process_generation: u64,
    pressure_generation: u64,
}

impl PairScope {
    fn matches(self, pair: &JointResourcePair) -> bool {
        self.process == pair.process
            && self.process_generation == pair.process_generation
            && self.pressure_generation == pair.pressure_generation
            && self.workload == pair.workload
            && self.identity.shares_live_scope(&pair.identity)
            && self.identity.world.workload_id == pair.identity.world.workload_id
            && self.identity.world.thermal_revision == pair.identity.world.thermal_revision
    }
}

/// Max ONE active cohort; no unbounded per-PID or per-user state. This book is
/// deliberately NOT saved in the machine checkpoint: a new daemon epoch has
/// no live PID/monotonic clock/source permits and must start from cold.
#[derive(Debug, Clone, Default)]
pub struct JointResourceBook {
    scope: Option<PairScope>,
    pending: Option<Pending>,
    last_process_sequence: u64,
    last_pressure_sequence: u64,
    ema_rss: f64,
    ema_pressure: f64,
    latest_ns: u64,
    /// Monotonic fence across completed, revoked and reauthorized source
    /// scopes in THIS runtime. A new Arc must not reuse a terminal RSS fact
    /// with its old same-tick clock even when its own sequence restarted.
    last_accepted_ns: u64,
    pair_count: u16,
    training_resolved: u16,
    heldout_scored: u16,
    heldout_rss_model_sum: f64,
    heldout_rss_baseline_sum: f64,
    heldout_pressure_model_sum: f64,
    heldout_pressure_baseline_sum: f64,
    censored: u16,
    cohorts_started: u64,
    retired_cohorts: u64,
    historical_censored: u64,
    last_censor: Option<JointResourceCensor>,
    historical_completed: u64,
    historical_rss_model_worse: u64,
    historical_pressure_model_worse: u64,
    closed: bool,
    /// Explicit owner retirement after completion disables same-scope
    /// consecutive cohorts until a new authorized source/scope transition.
    restart_blocked: bool,
}

impl JointResourceBook {
    /// Clear ONLY the current model/scope; aggregate historical outcomes
    /// remain descriptive and never authorize fresh source receipts.
    fn reset_active_preserving_history(&mut self) {
        let last_accepted_ns = self.last_accepted_ns;
        let cohorts_started = self.cohorts_started;
        let retired_cohorts = self.retired_cohorts;
        let historical_censored = self.historical_censored;
        let last_censor = self.last_censor;
        let historical_completed = self.historical_completed;
        let historical_rss_model_worse = self.historical_rss_model_worse;
        let historical_pressure_model_worse = self.historical_pressure_model_worse;
        *self = Self {
            last_accepted_ns,
            cohorts_started,
            retired_cohorts,
            historical_censored,
            last_censor,
            historical_completed,
            historical_rss_model_worse,
            historical_pressure_model_worse,
            ..Self::default()
        };
    }

    pub fn retire_if_process(&mut self, process: EntityId) {
        if self.scope.is_some_and(|scope| scope.process == process) {
            self.retire(JointResourceCensor::ProcessChanged);
        }
    }

    pub fn retire(&mut self, cause: JointResourceCensor) {
        if self.scope.is_some() && !self.closed {
            self.retired_cohorts = self.retired_cohorts.saturating_add(1);
            if self.pending.take().is_some() {
                self.censored = self.censored.saturating_add(1);
                self.historical_censored = self.historical_censored.saturating_add(1);
                self.last_censor = Some(cause);
            }
            self.closed = true;
        } else if self.scope.is_some() && self.closed {
            // A completed cohort is never counted as censored, but a later
            // optional-off/revoke/silent hard boundary still forbids reuse
            // of its numeric source generations on the next world tick.
            self.restart_blocked = true;
        }
    }

    /// Owner-only on a NEW producer Arc. A regrant with the SAME numeric
    /// generation cannot inherit an old pending EMA or a reserved holdout.
    pub fn reset_new_source(&mut self) {
        self.retire(JointResourceCensor::SourceChanged);
        self.reset_active_preserving_history();
    }

    pub fn is_live(&self) -> bool {
        self.scope.is_some() && !self.closed
    }

    pub fn pending_sample(&self) -> Option<JointResourceSampleWindow> {
        let scope = self.scope.filter(|_| !self.closed)?;
        Some(JointResourceSampleWindow {
            process: scope.process,
            target_ns: self.pending?.target_ns,
        })
    }

    /// A missing future pair is CENSORED at its ORIGINAL target+tolerance.
    /// No later successful value may replace that reserved training/holdout.
    pub fn tick(&mut self, now_ns: u64) {
        if self.is_live()
            && self.pending.is_some_and(|pending| {
                now_ns == 0
                    || now_ns > pending.target_ns.saturating_add(TOLERANCE_NS)
                    || now_ns >= pending.issued_ns.saturating_add(TTL_NS)
            })
        {
            self.retire(JointResourceCensor::MissingFuturePair);
        }
    }

    pub fn observe(&mut self, pair: JointResourcePair) -> bool {
        if pair.observed_ns == 0
            || pair.process.0 == 0
            || pair.process_generation == 0
            || pair.pressure_generation == 0
            || pair.process_sequence == 0
            || pair.pressure_sequence == 0
            || pair.rss_bytes > (1_u64 << 53)
            || !pair.pressure.is_finite()
            || !(0.0..=1.0).contains(&pair.pressure)
            || pair.observed_ns <= self.last_accepted_ns
        {
            return false;
        }
        if let Some(old) = self.scope.filter(|old| !old.matches(&pair)) {
            let cause = if old.process_generation != pair.process_generation
                || old.pressure_generation != pair.pressure_generation
            {
                JointResourceCensor::SourceChanged
            } else if old.process != pair.process {
                JointResourceCensor::ProcessChanged
            } else {
                JointResourceCensor::ContextChanged
            };
            self.retire(cause);
            self.reset_active_preserving_history();
        } else if self.closed
            && !self.restart_blocked
            && self.heldout_scored == HOLDOUT
            && self.censored == 0
        {
            // A completed 8+8 is FINAL, but a later independently witnessed
            // pair may preissue the first slot of a *cold* next cohort.
            // The terminal pair of the old holdout, replayed sequence or
            // timestamp can never seed a second cohort.
            if pair.observed_ns <= self.latest_ns
                || pair.process_sequence <= self.last_process_sequence
                || pair.pressure_sequence <= self.last_pressure_sequence
            {
                return false;
            }
            self.reset_active_preserving_history();
        }
        if self.scope.is_none() {
            // Do not automatically reuse a retired cohort within the same
            // scope after a missed future outcome. Only a new process/source
            // scope can begin a fresh technical experiment.
            if self.closed {
                return false;
            }
            self.scope = Some(PairScope {
                identity: pair.identity,
                workload: pair.workload,
                process: pair.process,
                process_generation: pair.process_generation,
                pressure_generation: pair.pressure_generation,
            });
            self.ema_rss = pair.rss_bytes as f64;
            self.ema_pressure = pair.pressure;
            self.latest_ns = pair.observed_ns;
            self.last_accepted_ns = pair.observed_ns;
            self.last_process_sequence = pair.process_sequence;
            self.last_pressure_sequence = pair.pressure_sequence;
            self.pair_count = 1;
            self.cohorts_started = self.cohorts_started.saturating_add(1);
            self.issue(&pair);
            return true;
        }
        if self.closed || pair.observed_ns <= self.latest_ns {
            return false;
        }
        let Some(pending) = self.pending else {
            return false;
        };
        if pair.process_sequence <= pending.prior_process_sequence
            || pair.pressure_sequence <= pending.prior_pressure_sequence
            || pair.observed_ns <= pending.issued_ns
        {
            // A replayed source sequence never becomes a new training label.
            return false;
        }
        let earliest = pending.target_ns.saturating_sub(TOLERANCE_NS);
        if pair.observed_ns < earliest {
            return false; // early pair is not a future target
        }
        if pair.observed_ns > pending.target_ns.saturating_add(TOLERANCE_NS)
            || pair.observed_ns >= pending.issued_ns.saturating_add(TTL_NS)
        {
            self.retire(JointResourceCensor::MissingFuturePair);
            return false;
        }
        let rss = pair.rss_bytes as f64;
        let pressure = pair.pressure;
        let training = self.training_resolved < TRAIN;
        if training {
            self.training_resolved += 1;
            // Model parameters are updated only on PREDECLARED training
            // labels, never on reserved holdout observations.
            self.ema_rss = self.ema_rss * 0.75 + rss * 0.25;
            self.ema_pressure = self.ema_pressure * 0.75 + pressure * 0.25;
        } else if self.heldout_scored < HOLDOUT {
            self.heldout_scored += 1;
            self.heldout_rss_model_sum += (rss - pending.model_rss).abs();
            self.heldout_rss_baseline_sum += (rss - pending.baseline_rss).abs();
            self.heldout_pressure_model_sum += (pressure - pending.model_pressure).abs();
            self.heldout_pressure_baseline_sum += (pressure - pending.baseline_pressure).abs();
        }
        self.pending = None;
        self.latest_ns = pair.observed_ns;
        self.last_accepted_ns = pair.observed_ns;
        self.last_process_sequence = pair.process_sequence;
        self.last_pressure_sequence = pair.pressure_sequence;
        self.pair_count = self.pair_count.saturating_add(1);
        if self.heldout_scored == HOLDOUT {
            self.closed = true; // all reserved future slots complete exactly once
            self.historical_completed = self.historical_completed.saturating_add(1);
            if self.heldout_rss_model_sum > self.heldout_rss_baseline_sum {
                self.historical_rss_model_worse = self.historical_rss_model_worse.saturating_add(1);
            }
            if self.heldout_pressure_model_sum > self.heldout_pressure_baseline_sum {
                self.historical_pressure_model_worse =
                    self.historical_pressure_model_worse.saturating_add(1);
            }
            return true;
        }
        self.issue(&pair);
        true
    }

    fn issue(&mut self, pair: &JointResourcePair) {
        self.pending = Some(Pending {
            issued_ns: pair.observed_ns,
            target_ns: pair.observed_ns.saturating_add(TARGET_NS),
            prior_process_sequence: pair.process_sequence,
            prior_pressure_sequence: pair.pressure_sequence,
            model_rss: self.ema_rss,
            baseline_rss: pair.rss_bytes as f64,
            model_pressure: self.ema_pressure,
            baseline_pressure: pair.pressure,
        });
    }

    pub fn evidence(&self) -> JointResourceEvidence {
        let complete =
            self.training_resolved == TRAIN && self.heldout_scored == HOLDOUT && self.censored == 0;
        let divisor = f64::from(HOLDOUT);
        JointResourceEvidence {
            cohorts_started: self.cohorts_started,
            pair_count: self.pair_count,
            training_resolved: self.training_resolved,
            heldout_scored: self.heldout_scored,
            censored: self.censored,
            retired_cohorts: self.retired_cohorts,
            historical_censored: self.historical_censored,
            last_censor: self.last_censor,
            historical_completed: self.historical_completed,
            historical_rss_model_worse: self.historical_rss_model_worse,
            historical_pressure_model_worse: self.historical_pressure_model_worse,
            live: self.is_live(),
            // Provenance of accepted technical pairs, NOT current permission.
            source_1_and_6_direct: self.scope.is_some() && self.pair_count > 0,
            rss_model_mae_bytes: complete.then_some(self.heldout_rss_model_sum / divisor),
            rss_persistence_mae_bytes: complete.then_some(self.heldout_rss_baseline_sum / divisor),
            pressure_model_mae_fraction: complete
                .then_some(self.heldout_pressure_model_sum / divisor),
            pressure_persistence_mae_fraction: complete
                .then_some(self.heldout_pressure_baseline_sum / divisor),
            independent_task_verified: false,
            causal_proof: false,
            net_benefit_verified: false,
            core_authority: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::world_state::WorldIdentity;

    fn pair(index: u64) -> JointResourcePair {
        JointResourcePair {
            identity: UnderstandingIdentity::new(WorldIdentity {
                daemon_epoch: 9,
                revision: index + 1,
                workload_id: 71,
                ..WorldIdentity::default()
            }),
            workload: WorkloadClass::Compiling,
            process: EntityId(0x1000_0000_0000_0123),
            process_generation: 1,
            pressure_generation: 1,
            process_sequence: index + 1,
            pressure_sequence: index + 1,
            observed_ns: 100_000_000_000 + index * TARGET_NS,
            rss_bytes: 200_000_000 + index * 1_000_000,
            pressure: 0.2 + index as f64 * 0.01,
        }
    }

    #[test]
    fn sixteen_resolved_pairs_freeze_holdout_and_only_then_expose_mae() {
        let mut book = JointResourceBook::default();
        assert!(book.observe(pair(0)));
        for i in 1..=16 {
            assert!(book.observe(pair(i)));
            let evidence = book.evidence();
            assert_eq!(evidence.training_resolved, i.min(8) as u16);
            assert_eq!(evidence.heldout_scored, i.saturating_sub(8) as u16);
            if i < 16 {
                assert_eq!(evidence.rss_model_mae_bytes, None);
                assert_eq!(evidence.pressure_persistence_mae_fraction, None);
            }
        }
        let result = book.evidence();
        assert_eq!(result.pair_count, 17);
        assert_eq!(result.cohorts_started, 1);
        assert_eq!(result.heldout_scored, 8);
        assert_eq!(result.historical_completed, 1);
        assert!(result.rss_model_mae_bytes.is_some());
        assert!(result.pressure_persistence_mae_fraction.is_some());
        assert!(!result.live);
        assert!(!result.core_authority);
        assert!(!result.causal_proof);
        assert!(!book.observe(pair(16))); // terminal heldout cannot seed again
        assert!(book.observe(pair(17))); // new, independently observed seed
        assert_eq!(book.evidence().cohorts_started, 2);
        assert_eq!(book.evidence().training_resolved, 0);
        assert_eq!(book.evidence().pair_count, 1);
        book.reset_new_source();
        let historical = book.evidence();
        assert_eq!(historical.historical_completed, 1);
        assert_eq!(historical.cohorts_started, 2);
        assert_eq!(historical.historical_rss_model_worse, 1);
        assert_eq!(historical.pair_count, 0);
        assert_eq!(historical.rss_model_mae_bytes, None);
    }

    #[test]
    fn joint_sampling_clock_targets_only_a_live_reserved_window() {
        let mut book = JointResourceBook::default();
        let seed = pair(0);
        assert!(book.pending_sample().is_none());
        assert!(book.observe(seed));
        let slot = book.pending_sample().unwrap();
        assert_eq!(slot.process, seed.process);
        assert_eq!(slot.target_ns(), seed.observed_ns + TARGET_NS);
        assert!(!slot.contains(slot.target_ns() - TOLERANCE_NS - 1));
        assert!(slot.contains(slot.target_ns() - TOLERANCE_NS));
        assert!(slot.contains(slot.target_ns() + TOLERANCE_NS));
        assert!(!slot.contains(slot.target_ns() + TOLERANCE_NS + 1));
        book.tick(slot.target_ns() + TOLERANCE_NS + 1);
        assert!(book.pending_sample().is_none());
        assert!(!book.observe(pair(2)));
    }

    #[test]
    fn missing_future_and_regrant_keep_historical_censorship_not_holdout() {
        let mut book = JointResourceBook::default();
        book.retire(JointResourceCensor::OptionalWorkBlocked);
        assert!(book.observe(pair(0)));
        assert!(!book.observe(pair(0))); // Replay never becomes outcome.
        let mut early = pair(1);
        early.observed_ns -= 600_000_000;
        assert!(!book.observe(early));
        assert_eq!(book.evidence().training_resolved, 0);
        book.tick(pair(1).observed_ns + TOLERANCE_NS + 1);
        assert_eq!(book.evidence().censored, 1);
        assert_eq!(book.evidence().historical_censored, 1);
        assert_eq!(
            book.evidence().last_censor,
            Some(JointResourceCensor::MissingFuturePair)
        );
        assert!(!book.observe(pair(2))); // No replacement of missing outcome.
        book.reset_new_source();
        assert_eq!(book.evidence().historical_censored, 1);
        assert_eq!(
            book.evidence().last_censor,
            Some(JointResourceCensor::MissingFuturePair)
        );
        assert_eq!(book.evidence().retired_cohorts, 1);
        assert!(book.observe(pair(3)));
        assert_eq!(book.evidence().training_resolved, 0);
        book.retire(JointResourceCensor::OptionalWorkBlocked);
        assert_eq!(book.evidence().historical_censored, 2);
        assert_eq!(
            book.evidence().last_censor,
            Some(JointResourceCensor::OptionalWorkBlocked)
        );
    }

    #[test]
    fn source_scope_and_pid_change_retire_without_score_reuse() {
        let mut book = JointResourceBook::default();
        assert!(book.observe(pair(0)));
        let mut replaced = pair(1);
        replaced.process = EntityId(replaced.process.0 + 1);
        assert!(book.observe(replaced));
        assert_eq!(book.evidence().retired_cohorts, 1);
        assert_eq!(book.evidence().historical_censored, 1);
        assert_eq!(book.evidence().pair_count, 1);
        let mut invalid = pair(2);
        invalid.process = replaced.process;
        invalid.rss_bytes = (1_u64 << 53) + 1;
        assert!(!book.observe(invalid));
        assert_eq!(book.evidence().pair_count, 1);
    }

    #[test]
    fn thermal_revision_crossing_censors_issued_pair_before_new_training() {
        let mut book = JointResourceBook::default();
        assert!(book.observe(pair(0)));
        let mut new_thermal = pair(1);
        new_thermal.identity.world.thermal_revision += 1;
        assert!(book.observe(new_thermal));
        assert_eq!(book.evidence().pair_count, 1);
        assert_eq!(book.evidence().training_resolved, 0);
        assert_eq!(book.evidence().historical_censored, 1);
        assert_eq!(book.evidence().retired_cohorts, 1);
    }

    #[test]
    fn r104_two_completed_sequential_cohorts_do_not_share_training_or_holdout() {
        let mut book = JointResourceBook::default();
        for index in 0..=16 {
            assert!(book.observe(pair(index)), "first cohort {index}");
        }
        let first = book.evidence();
        assert_eq!(first.historical_completed, 1);
        let mut replay = pair(17);
        replay.process_sequence = 16; // source1 replay cannot seed a new epoch
        assert!(!book.observe(replay));
        replay = pair(17);
        replay.pressure_sequence = 16; // source6 replay also denied
        assert!(!book.observe(replay));
        replay = pair(17);
        replay.observed_ns = pair(16).observed_ns; // new sequence, same clock
        assert!(!book.observe(replay));
        assert_eq!(book.evidence(), first);

        // Pair 17 is a new issue, NOT the first outcome for its own cohort.
        let mut second_seed = pair(17);
        second_seed.rss_bytes = 180_000_000;
        second_seed.pressure = 0.2;
        assert!(book.observe(second_seed));
        let second = book.evidence();
        assert_eq!(second.cohorts_started, 2);
        assert_eq!(second.pair_count, 1);
        assert_eq!(second.training_resolved, 0);
        assert_eq!(second.heldout_scored, 0);
        assert_eq!(second.rss_model_mae_bytes, None);
        assert_eq!(second.historical_completed, 1);
        // Every reserved label is STRICTLY after the new pre-issued seed.
        // The second method actually outperforms last-value persistence
        // on a predeclared alternating workload, whereas the first rising
        // trend underperformed. Both outcomes must survive in history.
        for index in 18..=33 {
            let mut observed = pair(index);
            observed.rss_bytes = if index.is_multiple_of(2) {
                220_000_000
            } else {
                180_000_000
            };
            observed.pressure = if index.is_multiple_of(2) { 0.8 } else { 0.2 };
            assert!(book.observe(observed), "second cohort {index}");
        }
        let complete = book.evidence();
        assert_eq!(complete.cohorts_started, 2);
        assert_eq!(complete.historical_completed, 2);
        assert_eq!(complete.pair_count, 17);
        assert_eq!(complete.training_resolved, 8);
        assert_eq!(complete.heldout_scored, 8);
        assert!(complete.rss_model_mae_bytes.is_some());
        assert_eq!(complete.historical_rss_model_worse, 1);
        assert_eq!(complete.historical_pressure_model_worse, 1);
        assert!(
            complete.rss_model_mae_bytes.unwrap() < complete.rss_persistence_mae_bytes.unwrap()
        );
        assert!(
            complete.pressure_model_mae_fraction.unwrap()
                < complete.pressure_persistence_mae_fraction.unwrap()
        );
        assert!(!book.observe(pair(33)));
        assert!(book.observe(pair(34)));
        assert_eq!(book.evidence().cohorts_started, 3);
        assert_eq!(book.evidence().historical_completed, 2);
        assert_eq!(book.evidence().pair_count, 1);
    }

    #[test]
    fn r105_aborted_second_cohort_censors_and_cannot_rearm_same_scope() {
        let mut book = JointResourceBook::default();
        for i in 0..=16 {
            assert!(book.observe(pair(i)));
        }
        assert!(book.observe(pair(17)));
        for i in 18..=25 {
            assert!(book.observe(pair(i)));
        }
        assert_eq!(book.evidence().training_resolved, 8);
        assert_eq!(book.evidence().heldout_scored, 0);
        // The next prospective heldout outcome is missing at its deadline.
        book.tick(pair(26).observed_ns + TOLERANCE_NS + 1);
        let negative = book.evidence();
        assert_eq!(negative.cohorts_started, 2);
        assert_eq!(negative.historical_completed, 1);
        assert_eq!(negative.historical_censored, 1);
        assert_eq!(negative.retired_cohorts, 1);
        assert_eq!(negative.heldout_scored, 0);
        assert_eq!(negative.rss_model_mae_bytes, None);
        for i in 27..=35 {
            assert!(!book.observe(pair(i)));
        }
        assert_eq!(book.evidence(), negative);
        book.reset_new_source();
        assert_eq!(book.evidence().historical_censored, 1);
        assert!(book.observe(pair(36)));
        assert_eq!(book.evidence().cohorts_started, 3);
        assert_eq!(book.evidence().historical_completed, 1);
    }

    #[test]
    fn r106_owner_retirement_after_completion_blocks_implicit_revival() {
        let mut book = JointResourceBook::default();
        for i in 0..=16 {
            assert!(book.observe(pair(i)));
        }
        assert_eq!(book.evidence().historical_completed, 1);
        book.retire(JointResourceCensor::OptionalWorkBlocked);
        assert!(!book.observe(pair(17)));
        assert_eq!(book.evidence().cohorts_started, 1);
        assert_eq!(book.evidence().historical_completed, 1);
        book.reset_new_source(); // new permission Arc, not an old handle
        assert!(!book.observe(pair(16))); // old terminal world stamp is fenced
        assert!(book.observe(pair(18)));
        assert_eq!(book.evidence().cohorts_started, 2);
        assert_eq!(book.evidence().historical_completed, 1);
    }
}

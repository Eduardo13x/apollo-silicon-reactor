//! Local conditional forecasts, not estimates of the causal value of a teacher.
pub mod resources;
use super::paired_forecast::{ForecastSelection, PairedForecastGate, SelectionAudit};
use crate::engine::{
    installation_identity::InstallationId, telemetry_medallion::HardwareRegime,
    workload_classifier::WorkloadMode,
};
use serde::{Deserialize, Serialize};
use std::time::Instant;

pub const NAMES: [&str; 6] = ["JEPA", "WM", "Markov", "MPC", "NARS", "RSI"];
pub type NativeFits = [[[f64; 2]; 4]; 3];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Origin {
    pub installation: InstallationId,
    pub hardware: HardwareRegime,
    pub generation: u64,
}

#[derive(Default, Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
struct Mean {
    count: u8,
    delta: f64,
}

impl Mean {
    fn observe(&mut self, delta: f64) {
        self.count = self.count.saturating_add(1).min(32);
        self.delta += (delta - self.delta) / f64::from(self.count);
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Prior {
    schema: u8,
    origin: Origin,
    means: [[[Mean; NAMES.len()]; 2]; 4],
    workload: [Mean; 4],
    native: NativeFits,
}

impl Prior {
    fn valid(&self) -> bool {
        self.schema == 1
            && self.origin.installation.is_known()
            && self.origin.hardware.is_known()
            && self
                .means
                .iter()
                .flatten()
                .flatten()
                .chain(&self.workload)
                .all(|m| m.count <= 32 && (-1.0..=1.0).contains(&m.delta))
            && self.native.iter().flatten().all(|[x, p]| {
                (-16.0..=16.0).contains(x) && (0.0..=16.0).contains(p) && x * x <= 16.0 * p + 1e-10
            })
    }
}

/// Invalid optional learning must not prevent recovery of unrelated safety state.
pub fn decode_prior<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<Box<Prior>>, D::Error> {
    let raw = serde_json::Value::deserialize(d)?;
    Ok(serde_json::from_value::<Prior>(raw)
        .ok()
        .filter(Prior::valid)
        .map(Box::new))
}

#[derive(Clone, Default)]
struct Skill {
    base: PairedForecastGate,
    incumbent: PairedForecastGate,
    workload: PairedForecastGate,
}

#[derive(Clone, Copy, Default, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Report {
    pub generation: u64,
    pub restored: bool,
    pub labels: u64,
    pub trained: [u64; NAMES.len()],
    pub compared: [u64; NAMES.len()],
    pub qualified: [bool; NAMES.len()],
    /// Only real candidate choices, compared to the incumbent.
    pub audit: SelectionAudit,
    /// Qualified ensemble withheld by the outer selector, vs persistence.
    pub shadow: SelectionAudit,
}

#[derive(Clone, Default)]
pub struct Pool {
    seed_pending: bool,
    prior: Option<Box<Prior>>,
    skills: Box<[[[Skill; NAMES.len()]; 2]; 4]>,
    epoch: u64,
    last_label: Option<Instant>,
    pub report: Report,
}

#[derive(Clone, Copy, Default)]
pub struct Signals {
    pub jepa_novelty: Option<f64>,
    pub world_drift: Option<f64>,
    pub markov_within_5s: Option<f64>,
    pub mpc: Option<usize>,
    pub nars_drift: Option<f64>,
    pub rsi_canary: Option<bool>,
}

#[derive(Clone, Copy)]
pub struct Trial {
    watts: bool,
    epoch: u64,
    has_votes: bool,
    issued: Instant,
    workload: f64,
    origin: Origin,
    context: usize,
    buckets: [Option<bool>; NAMES.len()],
    forecasts: [Option<f64>; NAMES.len()],
    base: f64,
    incumbent: f64,
    pub pick: f64,
}

impl Pool {
    pub fn bind(&mut self, origin: Origin) -> bool {
        if self.prior.as_ref().is_some_and(|p| p.origin == origin)
            || (self.prior.is_none()
                && (!origin.installation.is_known() || !origin.hardware.is_known()))
        {
            return false;
        }
        let changed = self.prior.is_some();
        *self = Self::default();
        if origin.installation.is_known() && origin.hardware.is_known() {
            self.report.generation = origin.generation;
            self.prior = Some(Box::new(Prior {
                schema: 1,
                origin,
                means: Default::default(),
                workload: Default::default(),
                native: Default::default(),
            }));
        }
        changed
    }

    pub fn checkpoint(&self) -> Option<Box<Prior>> {
        self.prior.clone()
    }

    pub fn restore(&mut self, prior: Option<Box<Prior>>) {
        *self = Self::default();
        if let Some(mut p) = prior.filter(|p| p.valid()) {
            // A restored estimate is at most four local observations, not a vote.
            for m in p
                .means
                .iter_mut()
                .flatten()
                .flatten()
                .chain(&mut p.workload)
            {
                m.count = m.count.min(4);
            }
            for [cross, power] in p.native.iter_mut().flatten() {
                *cross *= 0.25;
                *power *= 0.25;
            }
            self.report.generation = p.origin.generation;
            self.prior = Some(p);
            self.seed_pending = true;
            self.report.restored = true;
        }
    }

    pub fn take_native_seed(&mut self) -> Option<NativeFits> {
        if !std::mem::take(&mut self.seed_pending) {
            return None;
        }
        self.prior.as_ref().map(|p| p.native)
    }
    pub fn save_native(&mut self, fits: NativeFits) {
        if let Some(p) = &mut self.prior {
            p.native = fits;
        }
    }

    pub fn clear_trust(&mut self) {
        self.epoch = self.epoch.saturating_add(1);
        for skill in self.skills.iter_mut().flatten().flatten() {
            *skill = Skill::default();
        }
        self.report.qualified.fill(false);
    }

    pub fn propose(
        &mut self,
        now: Instant,
        mode: WorkloadMode,
        base: f64,
        incumbent: f64,
        signals: Signals,
    ) -> Option<Trial> {
        self.propose_axis(now, mode, base, incumbent, signals, false)
    }

    fn propose_axis(
        &mut self,
        now: Instant,
        mode: WorkloadMode,
        base: f64,
        incumbent: f64,
        signals: Signals,
        watts: bool,
    ) -> Option<Trial> {
        let p = self.prior.as_ref()?;
        if !valid_reading(base, watts) || !valid_reading(incumbent, watts) {
            return None;
        }
        // Bound the learned relative step, not the physical watt reading or
        // its loss. Fractions retain their original absolute-point scale.
        let project = |delta: f64| {
            if watts {
                (base + delta * base.max(1.0)).max(0.0)
            } else {
                (base + delta).clamp(0.0, 1.0)
            }
        };
        let context = match mode {
            WorkloadMode::Idle => 0,
            WorkloadMode::Build => 1,
            WorkloadMode::LlmInference => 2,
            WorkloadMode::Browsing => 3,
        };
        let split = |v: Option<f64>| v.filter(|x| (0.0..=1.0).contains(x)).map(|x| x >= 0.5);
        let buckets = [
            split(signals.jepa_novelty),
            signals
                .world_drift
                .filter(|x| (-1.0..=1.0).contains(x))
                .map(|x| x > 0.0),
            split(signals.markov_within_5s),
            signals.mpc.filter(|n| *n <= 4).map(|n| n != 0),
            split(signals.nars_drift),
            signals.rsi_canary,
        ];
        let mut forecasts = [None; NAMES.len()];
        let mut sum = 0.0;
        let mut votes = 0;
        self.report.qualified.fill(false);
        for (i, bucket) in buckets.iter().copied().enumerate() {
            let Some(b) = bucket else { continue };
            let m = p.means[context][usize::from(b)][i];
            if m.count < 8 {
                continue;
            }
            let value = project(m.delta);
            forecasts[i] = Some(value);
            let skill = &mut self.skills[context][usize::from(b)][i];
            skill.base.expire(now);
            skill.incumbent.expire(now);
            skill.workload.expire(now);
            if skill.base.selection(true) == ForecastSelection::Candidate
                && skill.workload.selection(true) == ForecastSelection::Candidate
                && skill.incumbent.selection(true) == ForecastSelection::Candidate
            {
                self.report.qualified[i] = true;
                sum += value;
                votes += 1;
            }
        }
        let pick = if votes == 0 {
            incumbent
        } else {
            sum / f64::from(votes)
        };
        // A teacher must add information beyond the drift common to this workload.
        let workload = project(p.workload[context].delta);
        Some(Trial {
            watts,
            epoch: self.epoch,
            has_votes: votes > 0,
            issued: now,
            workload,
            origin: p.origin,
            context,
            buckets,
            forecasts,
            base,
            incumbent,
            pick,
        })
    }

    pub fn resolve(&mut self, t: Trial, at: Instant, actual: f64, selected: bool) {
        let Some(p) = &mut self.prior else { return };
        if self.epoch != t.epoch
            || p.origin != t.origin
            || !valid_reading(actual, t.watts)
            || self
                .last_label
                .is_some_and(|last| at <= last || t.issued < last)
            || !t.window().contains(&at.saturating_duration_since(t.issued))
        {
            return;
        }
        self.last_label = Some(at);
        self.report.labels = self.report.labels.saturating_add(1);
        if selected {
            self.report.audit.record(t.incumbent, t.pick, actual);
        } else if t.has_votes {
            self.report.shadow.record(t.base, t.pick, actual);
        }
        let delta = if t.watts {
            ((actual - t.base) / t.base.max(1.0)).clamp(-1.0, 1.0)
        } else {
            actual - t.base
        };
        p.workload[t.context].observe(delta);
        for (i, bucket) in t.buckets.iter().copied().enumerate() {
            let Some(b) = bucket else { continue };
            if let Some(prediction) = t.forecasts[i] {
                let skill = &mut self.skills[t.context][usize::from(b)][i];
                let error = (prediction - actual).abs();
                for (gate, reference) in [
                    (&mut skill.workload, t.workload),
                    (&mut skill.base, t.base),
                    (&mut skill.incumbent, t.incumbent),
                ] {
                    let loss = (reference - actual).abs();
                    if t.watts {
                        gate.record_rate_errors(at, loss, error);
                    } else {
                        gate.record_errors(at, loss, error);
                    }
                }
                self.report.compared[i] = self.report.compared[i].saturating_add(1);
            }
            p.means[t.context][usize::from(b)][i].observe(delta);
            self.report.trained[i] = self.report.trained[i].saturating_add(1);
        }
    }
}

impl Trial {
    fn window(&self) -> std::ops::RangeInclusive<std::time::Duration> {
        use std::time::Duration;
        // Combined power is polled every third nominal 3s sensor interval.
        // The issue clock can already lag acquisition by up to 3s.
        let (min, max) = if self.watts { (6, 11) } else { (5, 7) };
        Duration::from_secs(min)..=Duration::from_secs(max)
    }
}

fn valid_reading(value: f64, watts: bool) -> bool {
    if watts {
        value.is_finite() && value >= 0.0 && value <= f64::from(f32::MAX)
    } else {
        (0.0..=1.0).contains(&value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn origin() -> Origin {
        Origin {
            installation: InstallationId(4),
            hardware: HardwareRegime {
                p_core_count: 4,
                e_core_count: 6,
                ram_gib: 16,
            },
            generation: 0,
        }
    }

    fn issue(pool: &mut Pool, start: Instant, n: u64) -> Trial {
        let up = n % 2 == 0;
        let x = if up { 0.8 } else { 0.2 };
        pool.propose(
            start + Duration::from_secs(6 * n),
            WorkloadMode::Browsing,
            0.5,
            if up { 0.55 } else { 0.45 },
            Signals {
                jepa_novelty: Some(x),
                world_drift: Some(x - 0.5),
                markov_within_5s: Some(x),
                mpc: Some(usize::from(up)),
                nars_drift: Some(x),
                rsi_canary: Some(up),
            },
        )
        .unwrap()
    }

    fn trained(start: Instant) -> Pool {
        let mut pool = Pool::default();
        pool.bind(origin());
        for n in 0..48 {
            let t = issue(&mut pool, start, n);
            assert_eq!(t.pick, t.incumbent);
            let actual = if n % 2 == 0 { 0.7 } else { 0.3 };
            let at = t.issued + Duration::from_secs(5);
            pool.resolve(t, at, actual, true);
            pool.resolve(t, at, actual, true);
        }
        assert_eq!(pool.report.labels, 48);
        assert_eq!(pool.report.compared, [32; 6]);
        pool
    }

    #[test]
    fn withheld_is_not_applied_and_wake_revokes_pending_labels() {
        let start = Instant::now();
        let mut pool = trained(start);
        let t = issue(&mut pool, start, 48);
        pool.resolve(t, t.issued + Duration::from_secs(5), 0.7, false);
        assert_eq!(pool.report.shadow.wins, 1);
        assert_eq!(pool.report.audit.changed, 0);
        let old = issue(&mut pool, start, 49);
        pool.clear_trust();
        pool.resolve(old, old.issued + Duration::from_secs(5), 0.3, true);
        assert_eq!(pool.report.labels, 49);
        assert_eq!(issue(&mut pool, start, 50).pick, 0.55);
    }

    #[test]
    fn separate_buckets_relearn_and_retire_after_losses() {
        let start = Instant::now();
        let mut pool = trained(start);
        let t = issue(&mut pool, start, 48);
        assert!((t.pick - 0.7).abs() < 1e-8);
        assert_eq!(pool.report.qualified, [true; 6]);
        for n in 48..64 {
            let t = issue(&mut pool, start, n);
            pool.resolve(t, t.issued + Duration::from_secs(5), 0.5, true);
        }
        assert_eq!(pool.report.audit.losses, 16);
        assert_eq!(issue(&mut pool, start, 64).pick, 0.55);
        assert_eq!(pool.report.qualified, [false; 6]);
    }

    #[test]
    fn checkpoint_preserves_priors_not_authority_and_rejects_foreign_history() {
        let start = Instant::now();
        let mut pool = trained(start);
        pool.save_native([[[1.0, 2.0]; 4]; 3]);
        let mut data = serde_json::to_value(pool.checkpoint()).unwrap();
        let mut loaded = Pool::default();
        loaded.restore(decode_prior(data.clone()).unwrap());
        loaded.bind(origin());
        assert!(loaded.report.restored);
        assert_eq!(loaded.take_native_seed().unwrap()[0][0], [0.25, 0.5]);
        assert!(loaded.take_native_seed().is_none());
        assert_eq!(loaded.checkpoint().unwrap().means[3][1][0].count, 4);
        let t = issue(&mut loaded, start, 48);
        assert_eq!(t.pick, t.incumbent);
        loaded.bind(Origin {
            installation: InstallationId(5),
            ..origin()
        });
        loaded.resolve(t, t.issued + Duration::from_secs(5), 0.5, true);
        assert_eq!(loaded.report.labels, 0);
        assert!(!loaded.report.restored);
        data["native"][0][0][1] = serde_json::json!(-1.0);
        assert!(decode_prior(data).unwrap().is_none());
    }

    #[test]
    fn missing_signals_cannot_win_and_common_drift_is_not_expert_skill() {
        let mut pool = Pool::default();
        pool.bind(origin());
        let start = Instant::now();
        for n in 0..35 {
            let t = pool
                .propose(
                    start + Duration::from_secs(6 * n),
                    WorkloadMode::Build,
                    0.5,
                    0.51,
                    Signals {
                        mpc: Some(1),
                        nars_drift: Some(f64::NAN),
                        ..Default::default()
                    },
                )
                .unwrap();
            pool.resolve(t, t.issued + Duration::from_secs(5), 0.75, false);
            assert_eq!(t.pick, 0.51);
        }
        assert_eq!(pool.report.trained, [0, 0, 0, 35, 0, 0]);
        assert_eq!(pool.report.audit.pairs, 0);
        let at = start + Duration::from_secs(220);
        let t = pool
            .propose(
                at,
                WorkloadMode::Idle,
                0.5,
                0.51,
                Signals {
                    mpc: Some(1),
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(t.forecasts[3].is_none());
        pool.resolve(t, at + Duration::from_secs(8), 0.75, true);
        assert_eq!(pool.report.labels, 35);
    }
}

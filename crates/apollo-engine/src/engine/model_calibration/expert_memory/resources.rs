//! Descriptive forecasts and empirical action responses have disjoint histories.
//! Neither path authorizes an action or creates experimental credit.
use super::{valid_reading, Mean, Origin, Pool, Prior, Report, Signals, Trial};
use crate::engine::{
    cognitive_contract::CognitiveIdentity,
    decision_ledger::{DecisionId, ObservedOutcome},
    telemetry_medallion::{
        ActuatorFamily, EvidenceProvenance, EvidenceTier, ResolvedActuatorEvidence, WORLD_AXIS_CPU,
        WORLD_AXIS_ENERGY, WORLD_AXIS_FLUIDITY, WORLD_AXIS_GPU,
    },
    workload_classifier::WorkloadMode,
};
use serde::{Deserialize, Serialize};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

pub const AXES: [&str; 5] = ["cpu", "gpu", "ram", "watts", "fluidity"];
const POWER: usize = 3;
const HISTORY: usize = 128;
type Values = [Option<f64>; AXES.len()];
pub type Samples = [Option<(Instant, f64)>; AXES.len()];

#[derive(Clone, Copy)]
pub struct Frame {
    pub identity: CognitiveIdentity,
    pub cycle: u64,
    pub mode: WorkloadMode,
    pub signals: Signals,
    pub issued: Instant,
    pub samples: Samples,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct AxisStatus {
    pub prediction: Option<f64>,
    pub censored: u64,
    pub selector: Report,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Status {
    pub axes: [AxisStatus; AXES.len()],
    pub accepted_decisions: u64,
    pub measured: [u64; AXES.len()],
    pub last_family: Option<ActuatorFamily>,
    pub horizon_cycles: u64,
    pub expected_change: Values,
    pub response_audit: [super::SelectionAudit; AXES.len()],
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
struct Response {
    horizon: u64,
    changes: [Mean; AXES.len()],
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct History {
    schema: u8,
    origin: Origin,
    axes: [Box<Prior>; AXES.len()],
    responses: [Response; ActuatorFamily::ALL.len()],
}

impl History {
    fn valid(&self) -> bool {
        self.schema == 1
            && self
                .axes
                .iter()
                .all(|p| p.origin == self.origin && p.valid())
            && self.responses.iter().all(|r| {
                r.changes.iter().enumerate().all(|(i, m)| {
                    m.count <= 32
                        && (m.count == 0 || r.horizon > 0)
                        && valid_reading(m.delta.abs(), i == POWER)
                })
            })
    }
}

pub fn decode<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Box<History>>, D::Error> {
    let raw = serde_json::Value::deserialize(d)?;
    Ok(serde_json::from_value::<History>(raw)
        .ok()
        .filter(History::valid)
        .map(Box::new))
}

#[derive(Clone, Default)]
struct Lane {
    pool: Pool,
    pending: Option<Trial>,
    watermark: Option<(Instant, f64)>,
    censored: u64,
}

impl Lane {
    fn cancel(&mut self) {
        if self.pending.take().is_some() {
            self.censored = self.censored.saturating_add(1);
        }
        self.pool.report.qualified.fill(false);
    }

    fn advance(&mut self, frame: &Frame, i: usize) {
        let now = frame.issued;
        if self.pending.is_some_and(|t| {
            now.saturating_duration_since(t.issued) > *t.window().end() + Duration::from_secs(3)
        }) {
            self.cancel();
        }
        // An asynchronous producer can miss an intermediate tick. Only its
        // acquisition time can close a window, never a publication timestamp.
        let Some((at, v)) = frame.samples[i] else {
            return;
        };
        if !valid_reading(v, i == POWER)
            || !now
                .checked_duration_since(at)
                .is_some_and(|age| age <= Duration::from_secs(3))
        {
            self.cancel();
            return;
        }
        if let Some((last, old)) = self.watermark {
            if at < last || (at == last && v != old) {
                self.cancel();
                return;
            }
            if at == last {
                return;
            }
        }
        self.watermark = Some((at, v));
        if let Some(t) = self.pending {
            let age = at.saturating_duration_since(t.issued);
            if age < *t.window().start() {
                return;
            }
            if age > *t.window().end() {
                self.cancel();
            } else {
                self.pending = None;
                self.pool.resolve(t, at, v, true);
            }
        }
        // Unlike pressure, no independently calibrated incumbent is assumed.
        // The fallback and audit reference are both persistence.
        self.pending = self
            .pool
            .propose_axis(now, frame.mode, v, v, frame.signals, i == POWER);
    }
}

#[derive(Clone, Default)]
pub struct Bank {
    // Same-cycle source stamps, never written into the checkpoint.
    trace: Vec<Option<(Frame, Option<Arc<Responses>>)>>,
    last_frame: Option<(CognitiveIdentity, u64, WorkloadMode, Instant)>,
    lanes: [Lane; AXES.len()],
    origin: Option<Origin>,
    last_intervention: Option<Instant>,
    responses: Arc<Responses>,
    status: Status,
}

type Responses = [Response; ActuatorFamily::ALL.len()];

impl Bank {
    pub fn checkpoint(&self) -> Option<Box<History>> {
        let origin = self.origin?;
        let [a, b, c, d, e] = self.lanes.each_ref().map(|l| l.pool.checkpoint());
        Some(Box::new(History {
            schema: 1,
            origin,
            axes: [a?, b?, c?, d?, e?],
            responses: *self.responses,
        }))
    }
    pub fn restore(&mut self, history: Option<Box<History>>) {
        *self = Self::default();
        let Some(h) = history.filter(|h| h.valid()) else {
            return;
        };
        self.trace.resize(HISTORY, None);
        self.origin = Some(h.origin);
        self.responses = Arc::new(h.responses);
        for r in Arc::make_mut(&mut self.responses).iter_mut() {
            for m in &mut r.changes {
                m.count = m.count.min(4);
            }
        }
        for (lane, p) in self.lanes.iter_mut().zip(h.axes) {
            lane.pool.restore(Some(p));
        }
    }
    pub fn bind(&mut self, origin: Origin) {
        if self.origin == Some(origin) {
            return;
        }
        if self.origin.is_some() {
            *self = Self::default();
        }
        if origin.installation.is_known() && origin.hardware.is_known() {
            self.trace.resize(HISTORY, None);
            for lane in &mut self.lanes {
                lane.pool.bind(origin);
            }
            self.origin = Some(origin);
        }
    }
    pub fn invalidate(&mut self) {
        self.last_frame = None;
        self.trace.fill(None);
        for lane in &mut self.lanes {
            lane.cancel();
            lane.pool.clear_trust();
        }
    }
    pub fn advance(&mut self, frame: Option<Frame>, clean: bool) {
        let Some(mut f) = frame.filter(|f| {
            self.origin
                .is_some_and(|o| o.generation == f.identity.generation.0)
                && CognitiveIdentity::try_new(f.identity.world, f.identity.generation).is_ok()
                && f.cycle != 0
                && !f.identity.world.sleeping
                && !f.identity.world.kill_switch
        }) else {
            if self.last_frame.take().is_some() {
                self.trace.fill(None);
                for lane in &mut self.lanes {
                    lane.cancel();
                }
            }
            return;
        };
        for (i, s) in f.samples.iter_mut().enumerate() {
            *s = s.filter(|(at, v)| {
                valid_reading(*v, i == POWER)
                    && f.issued
                        .checked_duration_since(*at)
                        .is_some_and(|age| age <= Duration::from_secs(3))
            });
        }
        // A later endpoint cannot repair an unobserved, different-session
        // or different-workload interval, even if the two endpoints match.
        if self.last_frame.is_some_and(|(id, n, mode, at)| {
            n.checked_add(1) != Some(f.cycle)
                || mode != f.mode
                || at >= f.issued
                || !id.world.shares_authority_with(f.identity.world)
                || f.identity.world.revision <= id.world.revision
        }) {
            self.trace.fill(None);
            for lane in &mut self.lanes {
                lane.cancel();
            }
        }
        self.last_frame = Some((f.identity, f.cycle, f.mode, f.issued));
        // Freeze the entire family table by reference before any learning
        // from this batch. Only accepted feedback can copy-on-write it.
        self.trace[f.cycle as usize % HISTORY] =
            Some((f, (!clean).then(|| Arc::clone(&self.responses))));
        if !clean {
            self.last_intervention = Some(f.issued);
            for lane in &mut self.lanes {
                lane.cancel();
            }
            return;
        }
        // A cached observation taken before a change cannot open a new
        // passive baseline even if the sensor remains within its TTL.
        if let Some(floor) = self.last_intervention {
            for sample in &mut f.samples {
                *sample = sample.filter(|(at, _)| *at > floor);
            }
        }
        for (i, lane) in self.lanes.iter_mut().enumerate() {
            lane.advance(&f, i);
        }
    }
    fn trace_at(&self, cycle: u64) -> Option<&(Frame, Option<Arc<Responses>>)> {
        self.trace
            .get(cycle as usize % HISTORY)
            .and_then(Option::as_ref)
            .filter(|(f, _)| f.cycle == cycle)
    }
    pub fn status(&self) -> Status {
        Status {
            axes: self.lanes.each_ref().map(|l| AxisStatus {
                prediction: l.pending.map(|t| t.pick),
                censored: l.censored,
                selector: l.pool.report,
            }),
            ..self.status
        }
    }
}

/// Actual before/after changes, not counterfactual savings. The causal gate
/// belongs to the original decision, not to each individual sensor.
pub struct ResponseSample {
    prediction: Values,
    base: Values,
    origin: Origin,
    family: ActuatorFamily,
    horizon: u64,
    delta: Values,
}

impl Bank {
    pub fn prepare_response(
        &self,
        id: DecisionId,
        e: &ResolvedActuatorEvidence,
        o: &ObservedOutcome,
    ) -> Option<ResponseSample> {
        let origin = self.origin?;
        let w = o.measurement_window();
        let a = o.pre_state();
        let b = o.post_state();
        if id.0 == 0
            || e.decision_id != Some(id)
            || o.decision_id() != id
            || e.id != o.action_id()
            || e.installation_id != origin.installation
            || e.hardware_regime != origin.hardware
            || e.tier != EvidenceTier::Gold
            || e.provenance != EvidenceProvenance::ObservedLocal
            || o.provenance() != EvidenceProvenance::ObservedLocal
            || o.intervention_overlap()
            || e.confounder_count != 0
            || !e.context_before.valid
            || w.horizon_cycles == 0
            || w.horizon_cycles != e.horizon_cycles
            || w.closed_cycle.checked_sub(w.opened_cycle) != Some(w.horizon_cycles)
            || w.opened_cycle != e.issued_cycle
            || w.closed_cycle != e.resolved_cycle
            || a.source_daemon_epoch == 0
            || a.source_daemon_epoch != b.source_daemon_epoch
            || a.workload != b.workload
            || a.total_ram_bytes != b.total_ram_bytes
        {
            return None;
        }
        let (before, table) = self.trace_at(w.opened_cycle)?;
        let (after, _) = self.trace_at(b.cycle)?;
        let index = ActuatorFamily::ALL.iter().position(|f| *f == e.family)?;
        let frozen = table.as_ref()?[index];
        if before.identity.world.daemon_epoch != a.source_daemon_epoch
            || before.mode != after.mode
            || !before
                .identity
                .world
                .shares_authority_with(after.identity.world)
        {
            return None;
        }
        let mask = [
            Some(WORLD_AXIS_CPU),
            Some(WORLD_AXIS_GPU),
            None,
            Some(WORLD_AXIS_ENERGY),
            Some(WORLD_AXIS_FLUIDITY),
        ];
        let delta: Values = std::array::from_fn(|i| {
            if mask[i].is_some_and(|axis| !e.net_state_delta.is_observed(axis)) {
                return None;
            }
            let ((start, x), (end, y)) = (before.samples[i]?, after.samples[i]?);
            (start <= before.issued && end > before.issued).then_some(y - x)
        });
        delta.iter().any(Option::is_some).then_some(ResponseSample {
            prediction: frozen
                .changes
                .map(|m| (frozen.horizon == w.horizon_cycles && m.count >= 8).then_some(m.delta)),
            base: before.samples.map(|s| s.map(|(_, v)| v)),
            origin,
            family: e.family,
            horizon: w.horizon_cycles,
            delta,
        })
    }

    /// Called only after the unified learner has accepted a new DecisionId.
    pub fn learn_accepted(&mut self, s: ResponseSample) {
        if self.origin != Some(s.origin) {
            return;
        }
        let Some(index) = ActuatorFamily::ALL.iter().position(|f| *f == s.family) else {
            return;
        };
        let response = &mut Arc::make_mut(&mut self.responses)[index];
        if response.horizon != s.horizon {
            *response = Response {
                horizon: s.horizon,
                ..Default::default()
            };
        }
        for (i, value) in s.delta.into_iter().enumerate() {
            if let Some(delta) = value {
                if let (Some(x), Some(pred)) = (s.base[i], s.prediction[i]) {
                    let estimate = if i == POWER {
                        (x + pred).max(0.0)
                    } else {
                        (x + pred).clamp(0.0, 1.0)
                    };
                    self.status.response_audit[i].record(x, estimate, x + delta);
                }
                response.changes[i].observe(delta);
                self.status.measured[i] = self.status.measured[i].saturating_add(1);
            }
        }
        self.status.accepted_decisions = self.status.accepted_decisions.saturating_add(1);
        self.status.last_family = Some(s.family);
        self.status.horizon_cycles = s.horizon;
        self.status.expected_change = response.changes.map(|m| (m.count >= 8).then_some(m.delta));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::{
        installation_identity::InstallationId, rsi::GenerationId,
        telemetry_medallion::HardwareRegime, world_state::WorldIdentity,
    };
    fn local() -> Origin {
        Origin {
            installation: InstallationId(8),
            hardware: HardwareRegime {
                p_core_count: 4,
                e_core_count: 6,
                ram_gib: 16,
            },
            generation: 1,
        }
    }
    fn frame(start: Instant, n: u64) -> Frame {
        let issued = start + Duration::from_secs(n);
        Frame {
            identity: CognitiveIdentity::try_new(
                WorldIdentity {
                    daemon_epoch: 42,
                    revision: n + 1,
                    capability_revision: 1,
                    ..Default::default()
                },
                GenerationId(1),
            )
            .unwrap(),
            cycle: n + 1,
            mode: WorkloadMode::Build,
            issued,
            signals: Signals {
                mpc: Some(0),
                ..Default::default()
            },
            samples: [0.3, 0.2, 0.6, 12.0, 0.85].map(|v| Some((issued, v))),
        }
    }

    #[test]
    fn asynchronous_axes_use_actual_acquisition_and_watts_not_fraction() {
        let mut b = Bank::default();
        b.bind(local());
        let start = Instant::now();
        for n in 0..=10 {
            let mut f = frame(start, n);
            f.samples[1] = Some((start, 0.2));
            f.samples[2] = None;
            f.samples[POWER] = if n < 9 {
                Some((start, 12.0))
            } else {
                Some((start + Duration::from_secs(9), 15.0))
            };
            b.advance(Some(f), true);
        }
        let s = b.status();
        assert_eq!(s.axes.map(|a| a.selector.labels), [2, 0, 0, 1, 2]);
        assert_eq!(s.axes[POWER].selector.audit.baseline_error, 3.0);
    }

    #[test]
    fn action_pause_or_context_change_cannot_train_passive_forecasts() {
        for case in 0..4 {
            let mut b = Bank::default();
            b.bind(local());
            let start = Instant::now();
            for n in 0..=5 {
                let mut f = frame(start, n);
                if n == 3 && case == 1 {
                    f.identity.world.session_revision += 1;
                }
                if n == 3 && case == 2 {
                    b.invalidate();
                }
                b.advance((n != 3 || case != 3).then_some(f), n != 3 || case != 0);
            }
            assert!(b
                .status()
                .axes
                .iter()
                .all(|a| a.selector.labels == 0 && a.censored > 0));
        }
    }

    #[test]
    fn missing_tick_invalidates_both_sides_even_after_an_actuation() {
        let mut b = Bank::default();
        b.bind(local());
        let start = Instant::now();
        b.advance(Some(frame(start, 0)), false);
        assert!(b.trace_at(1).is_some());
        b.advance(None, false);
        b.advance(Some(frame(start, 2)), true);
        assert!(b.trace_at(1).is_none());
        assert!(b.trace_at(3).is_some());
    }

    #[test]
    fn actual_response_is_signed_scoped_and_never_replays_an_open_window() {
        let mut b = Bank::default();
        b.bind(local());
        let start = Instant::now();
        b.advance(Some(frame(start, 0)), false);
        for _ in 0..8 {
            b.learn_accepted(ResponseSample {
                origin: local(),
                family: ActuatorFamily::Boost,
                horizon: 5,
                base: [Some(0.5); 5],
                prediction: [None; 5],
                delta: [Some(0.1), None, None, None, Some(-0.2)],
            });
        }
        assert_eq!(b.status().expected_change[4], Some(-0.2));
        assert_eq!(b.status().measured, [8, 0, 0, 0, 8]);
        let frozen = b.trace_at(1).unwrap().1.as_ref().unwrap();
        assert_eq!(frozen[0].changes[0].count, 0);
        b.advance(Some(frame(start, 1)), true);
        let mut data = serde_json::to_value(b.checkpoint()).unwrap();
        let mut restored = Bank::default();
        restored.restore(decode(data.clone()).unwrap());
        restored.bind(local());
        assert!(restored.trace_at(1).is_none());
        assert!(restored
            .status()
            .axes
            .iter()
            .all(|a| a.selector.restored && a.prediction.is_none()));
        assert_eq!(restored.responses[0].changes[4].count, 4);
        restored.bind(Origin {
            generation: 2,
            ..local()
        });
        assert_eq!(restored.responses[0].changes[4].count, 0);
        data["schema"] = serde_json::json!(99);
        assert!(decode(data).unwrap().is_none());
    }
}

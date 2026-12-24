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
    last_evidence: Option<SensorPriorEvidence>,
}

/// Original accepted sensor input retained with the prior it trained.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
struct SensorPriorEvidence {
    origin: Origin,
    epoch: u64,
    context: u8,
    buckets: [Option<bool>; super::NAMES.len()],
    base: f64,
    actual: f64,
    delta: f64,
    watts: bool,
    elapsed_nanos: u64,
    cycle: u64,
}

impl SensorPriorEvidence {
    fn valid(self) -> bool {
        self.origin.installation.is_known()
            && self.origin.hardware.is_known()
            && self.context < 4
            && self.base.is_finite()
            && self.actual.is_finite()
            && self.delta.is_finite()
            && self.elapsed_nanos <= 11_000_000_000
            && self.cycle > 0
            && valid_reading(self.base, self.watts)
            && valid_reading(self.actual, self.watts)
            && {
                let expected = if self.watts {
                    ((self.actual - self.base) / self.base.max(1.0)).clamp(-1.0, 1.0)
                } else {
                    self.actual - self.base
                };
                (self.delta - expected).abs() <= 8.0 * f64::EPSILON * (1.0 + expected.abs())
            }
            && if self.watts {
                (6_000_000_000..=11_000_000_000).contains(&self.elapsed_nanos)
            } else {
                (5_000_000_000..=7_000_000_000).contains(&self.elapsed_nanos)
            }
    }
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
                let mut candidate = self.pool.clone();
                candidate.resolve(t, at, v, true);
                if verifies_sensor_prior(&self.pool, &candidate, t, at, v) {
                    self.pool = candidate;
                    let elapsed = at.saturating_duration_since(t.issued);
                    let delta = if t.watts {
                        ((v - t.base) / t.base.max(1.0)).clamp(-1.0, 1.0)
                    } else {
                        v - t.base
                    };
                    self.last_evidence = Some(SensorPriorEvidence {
                        origin: t.origin,
                        epoch: t.epoch,
                        context: t.context as u8,
                        buckets: t.buckets,
                        base: t.base,
                        actual: v,
                        delta,
                        watts: t.watts,
                        elapsed_nanos: elapsed.as_nanos().min(u128::from(u64::MAX)) as u64,
                        cycle: frame.cycle,
                    });
                } else {
                    self.censored = self.censored.saturating_add(1);
                    self.pool.clear_trust();
                    self.last_evidence = None;
                }
            }
        }
        // Unlike pressure, no independently calibrated incumbent is assumed.
        // The fallback and audit reference are both persistence.
        self.pending = self
            .pool
            .propose_axis(now, frame.mode, v, v, frame.signals, i == POWER);
    }
}

/// Verify the retained trial and acquisition against every prior cell.
/// This does not call Pool::resolve or Mean::observe.
fn verifies_sensor_prior(before: &Pool, after: &Pool, t: Trial, at: Instant, actual: f64) -> bool {
    let (Some(old), Some(new)) = (before.checkpoint(), after.checkpoint()) else {
        return false;
    };
    if !old.valid()
        || !new.valid()
        || old.origin != new.origin
        || old.schema != new.schema
        || old.native != new.native
        || t.context >= old.workload.len()
    {
        return false;
    }
    let eligible = before.epoch == t.epoch
        && old.origin == t.origin
        && valid_reading(actual, t.watts)
        && valid_reading(t.base, t.watts)
        && before
            .last_label
            .is_none_or(|last| at > last && t.issued >= last)
        && at
            .checked_duration_since(t.issued)
            .is_some_and(|age| t.window().contains(&age));
    if !eligible {
        return old == new
            && before.last_label == after.last_label
            && before.report.labels == after.report.labels;
    }
    if after.last_label != Some(at) || after.report.labels != before.report.labels.saturating_add(1)
    {
        return false;
    }
    let delta = if t.watts {
        ((actual - t.base) / t.base.max(1.0)).clamp(-1.0, 1.0)
    } else {
        actual - t.base
    };
    let check = |a: Mean, b: Mean, changed: bool| {
        if !changed {
            return a == b;
        }
        let n = (u16::from(a.count) + 1).min(32);
        let w = f64::from(n);
        let expected = ((w - 1.0) * a.delta + delta) / w;
        u16::from(b.count) == n
            && (b.delta - expected).abs()
                <= 8.0 * f64::EPSILON * (1.0 + a.delta.abs() + delta.abs())
    };
    for c in 0..old.workload.len() {
        if !check(old.workload[c], new.workload[c], c == t.context) {
            return false;
        }
        for bucket in 0..2 {
            for i in 0..t.buckets.len() {
                if !check(
                    old.means[c][bucket][i],
                    new.means[c][bucket][i],
                    c == t.context && t.buckets[i].map(usize::from) == Some(bucket),
                ) {
                    return false;
                }
            }
        }
    }
    true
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
    committed_snapshot: Option<DurableResponses>,
}

type Responses = [Response; ActuatorFamily::ALL.len()];

/// Committed response parameters and auxiliary history; never live trials.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DurableResponses {
    origin: Origin,
    responses: Responses,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    auxiliary: Option<AuxiliaryHistory>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct AuxiliaryHistory {
    priors: [Box<Prior>; AXES.len()],
    evidence: [Option<SensorPriorEvidence>; AXES.len()],
    accepted: u64,
    measured: [u64; AXES.len()],
    last_family: Option<ActuatorFamily>,
    horizon: u64,
    expected: Values,
    audits: [[u64; 7]; AXES.len()],
}

fn audit_bits(a: super::SelectionAudit) -> [u64; 7] {
    [
        a.pairs,
        a.changed,
        a.wins,
        a.losses,
        a.baseline_error.to_bits(),
        a.changed_baseline_error.to_bits(),
        a.changed_pick_error.to_bits(),
    ]
}

fn audit_from_bits(a: [u64; 7]) -> super::SelectionAudit {
    super::SelectionAudit {
        pairs: a[0],
        changed: a[1],
        wins: a[2],
        losses: a[3],
        baseline_error: f64::from_bits(a[4]),
        changed_baseline_error: f64::from_bits(a[5]),
        changed_pick_error: f64::from_bits(a[6]),
    }
}

impl DurableResponses {
    pub(crate) fn valid(&self) -> bool {
        self.origin.installation.is_known()
            && self.origin.hardware.is_known()
            && self.auxiliary.as_ref().is_none_or(|a| {
                a.priors
                    .iter()
                    .all(|p| p.origin == self.origin && p.valid())
                    && a.evidence
                        .iter()
                        .flatten()
                        .all(|e| e.valid() && e.origin == self.origin)
                    && a.measured.iter().all(|n| *n <= a.accepted)
                    && a.audits.iter().enumerate().all(|(i, b)| {
                        b[0] <= a.measured[i]
                            && b[1] <= b[0]
                            && b[2].saturating_add(b[3]) <= b[1]
                            && b[4..].iter().all(|v| {
                                let x = f64::from_bits(*v);
                                x.is_finite() && x >= 0.0
                            })
                    })
                    && match a.last_family {
                        Some(f) => ActuatorFamily::ALL
                            .iter()
                            .position(|x| *x == f)
                            .is_some_and(|i| {
                                a.horizon == self.responses[i].horizon
                                    && a.expected
                                        == self.responses[i]
                                            .changes
                                            .map(|m| (m.count >= 8).then_some(m.delta))
                            }),
                        None => {
                            a.accepted == 0 && a.horizon == 0 && a.expected == [None; AXES.len()]
                        }
                    }
            })
            && self.responses.iter().all(|r| {
                r.changes.iter().enumerate().all(|(i, m)| {
                    m.count <= 32
                        && (m.count == 0 || r.horizon > 0)
                        && valid_reading(m.delta.abs(), i == POWER)
                })
            })
    }
}

impl Bank {
    pub(crate) fn durable_responses(&self) -> Option<DurableResponses> {
        if let Some(snapshot) = &self.committed_snapshot {
            return Some(snapshot.clone());
        }
        let [a, b, c, d, e] = self.lanes.each_ref().map(|l| l.pool.checkpoint());
        Some(DurableResponses {
            origin: self.origin?,
            responses: *self.responses,
            auxiliary: Some(AuxiliaryHistory {
                priors: [a?, b?, c?, d?, e?],
                evidence: self.lanes.each_ref().map(|lane| lane.last_evidence),
                accepted: self.status.accepted_decisions,
                measured: self.status.measured,
                last_family: self.status.last_family,
                horizon: self.status.horizon_cycles,
                expected: self.status.expected_change,
                audits: self.status.response_audit.map(audit_bits),
            }),
        })
    }

    pub fn restore_durable_responses(&mut self, committed: Option<&DurableResponses>) {
        self.committed_snapshot = None;
        self.responses = Arc::new(Default::default());
        if let Some(committed) = committed.filter(|c| c.valid()) {
            self.bind(committed.origin);
            self.responses = Arc::new(committed.responses);
            if let Some(a) = &committed.auxiliary {
                for (lane, prior) in self.lanes.iter_mut().zip(&a.priors) {
                    *lane = Lane::default();
                    lane.pool.restore(Some(prior.clone()));
                }
                for (lane, evidence) in self.lanes.iter_mut().zip(a.evidence) {
                    lane.last_evidence = evidence;
                }
                self.trace.fill(None);
                self.last_frame = None;
                self.last_intervention = None;
                self.status = Status::default();
                self.status.accepted_decisions = a.accepted;
                self.status.measured = a.measured;
                self.status.last_family = a.last_family;
                self.status.horizon_cycles = a.horizon;
                self.status.expected_change = a.expected;
                self.status.response_audit = a.audits.map(audit_from_bits);
            }
            self.committed_snapshot = Some(committed.clone());
        }
    }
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
        let prior_evidence = self.lanes.each_ref().map(|lane| lane.last_evidence);
        for (i, lane) in self.lanes.iter_mut().enumerate() {
            lane.advance(&f, i);
        }
        if prior_evidence != self.lanes.each_ref().map(|lane| lane.last_evidence) {
            self.committed_snapshot = None;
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

    /// Consume the authenticated resource candidate before the next decision.
    /// Equality makes repeated calls idempotent and avoids resetting live windows.
    pub(crate) fn consume_committed_history(
        &mut self,
        committed: Option<&DurableResponses>,
    ) -> bool {
        let Some(committed) = committed else {
            return false;
        };
        if !committed.valid() {
            return false;
        }
        if self.durable_responses().as_ref() == Some(committed) {
            return true;
        }
        self.restore_durable_responses(Some(committed));
        self.durable_responses().as_ref() == Some(committed)
    }
}

/// Actual before/after changes, not counterfactual savings. The causal gate
/// belongs to the original decision, not to each individual sensor.
#[derive(Clone)]
pub struct ResponseSample {
    decision_id: DecisionId,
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
            decision_id: id,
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
        self.committed_snapshot = None;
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

    pub(crate) fn accepts_sample(&self, sample: &ResponseSample, id: DecisionId) -> bool {
        sample.decision_id == id && self.origin == Some(sample.origin)
    }

    /// Independent algebraic check: no call to Mean::observe or learn_accepted.
    pub(crate) fn verifies_response_update(
        &self,
        sample: &ResponseSample,
        candidate: &Bank,
    ) -> bool {
        if !self.accepts_sample(sample, sample.decision_id)
            || candidate.origin != self.origin
            || sample.horizon == 0
            || !sample.delta.iter().any(Option::is_some)
            || !self.durable_responses().is_some_and(|r| r.valid())
            || !candidate.durable_responses().is_some_and(|r| r.valid())
        {
            return false;
        }
        for (index, family) in ActuatorFamily::ALL.iter().enumerate() {
            let old = self.responses[index];
            let new = candidate.responses[index];
            if *family != sample.family {
                if old != new {
                    return false;
                }
                continue;
            }
            if new.horizon != sample.horizon {
                return false;
            }
            for (axis, delta) in sample.delta.iter().enumerate() {
                let prior = if old.horizon == sample.horizon {
                    old.changes[axis]
                } else {
                    Mean::default()
                };
                let actual = new.changes[axis];
                match delta {
                    None if actual != prior => return false,
                    None => {}
                    Some(value) => {
                        if !valid_reading(value.abs(), axis == POWER) {
                            return false;
                        }
                        let n = (u16::from(prior.count) + 1).min(32);
                        let weight = f64::from(n);
                        let expected = ((weight - 1.0) * prior.delta + value) / weight;
                        // Algebraically equivalent forms differ by floating-point rounding.
                        let tolerance =
                            8.0 * f64::EPSILON * (1.0 + prior.delta.abs() + value.abs());
                        if u16::from(actual.count) != n
                            || !actual.delta.is_finite()
                            || (actual.delta - expected).abs() > tolerance
                        {
                            return false;
                        }
                    }
                }
            }
        }
        let Some(before) = self.durable_responses().and_then(|r| r.auxiliary) else {
            return false;
        };
        let Some(after) = candidate.durable_responses().and_then(|r| r.auxiliary) else {
            return false;
        };
        if before.priors != after.priors
            || after.accepted != before.accepted.saturating_add(1)
            || after.last_family != Some(sample.family)
            || after.horizon != sample.horizon
        {
            return false;
        }
        for i in 0..AXES.len() {
            let mut expected = audit_from_bits(before.audits[i]);
            if after.measured[i]
                != before.measured[i].saturating_add(u64::from(sample.delta[i].is_some()))
            {
                return false;
            }
            if let (Some(delta), Some(base), Some(pred)) =
                (sample.delta[i], sample.base[i], sample.prediction[i])
            {
                let pick = if i == POWER {
                    (base + pred).max(0.0)
                } else {
                    (base + pred).clamp(0.0, 1.0)
                };
                let actual = base + delta;
                if [base, pick, actual]
                    .iter()
                    .all(|x| x.is_finite() && *x >= 0.0)
                {
                    let b = (base - actual).abs();
                    let e = (pick - actual).abs();
                    expected.pairs = expected.pairs.saturating_add(1);
                    expected.baseline_error += b;
                    if pick != base {
                        expected.changed = expected.changed.saturating_add(1);
                        expected.changed_baseline_error += b;
                        expected.changed_pick_error += e;
                        expected.wins = expected.wins.saturating_add(u64::from(e < b));
                        expected.losses = expected.losses.saturating_add(u64::from(e > b));
                    }
                }
            }
            if audit_bits(expected) != after.audits[i] {
                return false;
            }
        }
        true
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

    #[test]
    fn retained_sensor_trial_verifies_and_rejects_forged_prior() {
        let mut pool = Pool::default();
        pool.bind(local());
        let now = Instant::now();
        let trial = pool
            .propose_axis(
                now,
                WorkloadMode::Idle,
                0.5,
                0.5,
                Signals {
                    jepa_novelty: Some(0.8),
                    ..Default::default()
                },
                false,
            )
            .unwrap();
        let at = now + Duration::from_secs(6);
        let mut next = pool.clone();
        next.resolve(trial, at, 0.75, true);
        assert!(verifies_sensor_prior(&pool, &next, trial, at, 0.75));
        let mut forged = next.clone();
        forged.prior.as_mut().unwrap().workload[1].count = 1;
        assert!(!verifies_sensor_prior(&pool, &forged, trial, at, 0.75));
        assert!(!verifies_sensor_prior(&pool, &next, trial, at, 0.25));
        assert!(!verifies_sensor_prior(&pool, &next, trial, now, 0.75));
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
                decision_id: DecisionId(1),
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

    #[test]
    fn independent_response_verifier_checks_saturation_reset_and_tampering() {
        let mut bank = Bank::default();
        bank.bind(local());
        let mut sample = ResponseSample {
            decision_id: DecisionId(1),
            origin: local(),
            family: ActuatorFamily::Boost,
            horizon: 5,
            base: [None; 5],
            prediction: [None; 5],
            delta: [Some(0.25), None, None, None, Some(-0.125)],
        };
        for i in 0..40 {
            sample.delta[0] = Some(if i % 2 == 0 { 0.25 } else { -0.5 });
            let mut next = bank.clone();
            next.learn_accepted(sample.clone());
            assert!(bank.verifies_response_update(&sample, &next));
            let mut forged = next.clone();
            Arc::make_mut(&mut forged.responses)[0].changes[0].delta += 0.01;
            assert!(!bank.verifies_response_update(&sample, &forged));
            bank = next;
        }
        sample.horizon = 7;
        let mut next = bank.clone();
        next.learn_accepted(sample.clone());
        assert!(bank.verifies_response_update(&sample, &next));
        Arc::make_mut(&mut next.responses)[0].changes[1].count = 1;
        assert!(!bank.verifies_response_update(&sample, &next));
    }

    #[test]
    fn auxiliary_history_verifies_audit_and_recovers_committed_counters() {
        let mut bank = Bank::default();
        bank.bind(local());
        let sample = ResponseSample {
            decision_id: DecisionId(1),
            origin: local(),
            family: ActuatorFamily::Boost,
            horizon: 5,
            base: [Some(0.5), None, None, None, None],
            prediction: [Some(0.125), None, None, None, None],
            delta: [Some(0.25), None, None, None, None],
        };
        let mut next = bank.clone();
        next.learn_accepted(sample.clone());
        assert!(bank.verifies_response_update(&sample, &next));
        let mut forged = next.clone();
        forged.status.response_audit[0].baseline_error += 0.125;
        assert!(!bank.verifies_response_update(&sample, &forged));
        let committed = next.durable_responses().unwrap();
        let bytes = serde_json::to_vec(&committed).unwrap();
        let decoded: DurableResponses = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(decoded, committed);
        let mut recovered = Bank::default();
        recovered.restore_durable_responses(Some(&decoded));
        assert_eq!(recovered.status.accepted_decisions, 1);
        assert_eq!(recovered.status.measured, next.status.measured);
        assert_eq!(
            recovered.status.response_audit.map(audit_bits),
            next.status.response_audit.map(audit_bits)
        );
        assert_eq!(recovered.responses, next.responses);
        assert!(recovered.trace.iter().all(Option::is_none));
        assert_eq!(
            recovered.lanes[0].last_evidence,
            next.lanes[0].last_evidence
        );
    }

    #[test]
    fn committed_history_consumption_is_idempotent_and_restores_original_evidence() {
        let mut bank = Bank::default();
        bank.bind(local());
        let evidence = SensorPriorEvidence {
            origin: local(),
            epoch: 3,
            context: 0,
            buckets: [Some(true); super::super::NAMES.len()],
            base: 0.4,
            actual: 0.6,
            delta: 0.2,
            watts: false,
            elapsed_nanos: 6_000_000_000,
            cycle: 17,
        };
        bank.lanes[0].last_evidence = Some(evidence);
        let committed = bank.durable_responses().unwrap();
        let mut consumer = Bank::default();
        assert!(consumer.consume_committed_history(Some(&committed)));
        assert_eq!(consumer.lanes[0].last_evidence, Some(evidence));
        let watermark = consumer.lanes[0].watermark;
        assert!(consumer.consume_committed_history(Some(&committed)));
        assert_eq!(consumer.lanes[0].watermark, watermark);
        let mut corrupt = committed.clone();
        corrupt.auxiliary.as_mut().unwrap().evidence[0]
            .as_mut()
            .unwrap()
            .actual = f64::NAN;
        assert!(!consumer.consume_committed_history(Some(&corrupt)));
    }

    #[test]
    fn real_advance_retains_original_sensor_inputs_in_durable_candidate() {
        let mut bank = Bank::default();
        bank.bind(local());
        let start = Instant::now();
        bank.advance(Some(frame(start, 0)), true);
        let mut second = frame(start, 1);
        second.issued = start + Duration::from_secs(6);
        second.samples = second
            .samples
            .map(|sample| sample.map(|(_, value)| (second.issued, value)));
        bank.advance(Some(second), true);
        let committed = bank.durable_responses().unwrap();
        let evidence = committed.auxiliary.as_ref().unwrap().evidence;
        assert!(evidence.iter().all(Option::is_some));
        for item in evidence.into_iter().flatten() {
            assert!(item.valid());
            assert_eq!(item.cycle, 2);
            assert_eq!(item.origin, local());
        }
        let mut recovered = Bank::default();
        assert!(recovered.consume_committed_history(Some(&committed)));
        assert_eq!(
            recovered
                .durable_responses()
                .unwrap()
                .auxiliary
                .unwrap()
                .evidence,
            evidence
        );
    }
}

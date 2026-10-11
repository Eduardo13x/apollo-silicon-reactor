//! Shadow learning through the measured MaleCNS ALPN -> KC -> MBON pathway.
//! Only the engineering readout is trained; real internal edge counts remain
//! fixed. This is not a whole-fly or electrophysiological simulation.

use serde::{Deserialize, Serialize};

use super::world_state::WorldStateSnapshot;

pub(crate) const CELLS: usize = super::malecns_circuit::MBON_COUNT;
pub(crate) const ACTIVE: usize = 8;
const HORIZON_MS: u64 = 30_000;
const MAX_GAP_MS: u64 = 5_000;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AssociativeCensorReasons {
    pub boundary_change: u64,
    pub source_unavailable: u64,
    pub non_monotonic: u64,
    pub observation_gap: u64,
    pub connectome_unavailable: u64,
    pub replay_segment_ended: u64,
}

impl AssociativeCensorReasons {
    pub fn total(&self) -> u64 {
        self.boundary_change
            .saturating_add(self.source_unavailable)
            .saturating_add(self.non_monotonic)
            .saturating_add(self.observation_gap)
            .saturating_add(self.connectome_unavailable)
            .saturating_add(self.replay_segment_ended)
    }

    fn record(&mut self, reason: CensorReason) {
        let counter = match reason {
            CensorReason::BoundaryChange => &mut self.boundary_change,
            CensorReason::SourceUnavailable => &mut self.source_unavailable,
            CensorReason::NonMonotonic => &mut self.non_monotonic,
            CensorReason::ObservationGap => &mut self.observation_gap,
            CensorReason::ConnectomeUnavailable => &mut self.connectome_unavailable,
            CensorReason::ReplaySegmentEnded => &mut self.replay_segment_ended,
        };
        *counter = counter.saturating_add(1);
    }

    fn dominant(&self) -> &'static str {
        [
            (self.boundary_change, "boundary-change"),
            (self.source_unavailable, "source-unavailable"),
            (self.non_monotonic, "non-monotonic-observation"),
            (self.observation_gap, "observation-gap"),
            (self.connectome_unavailable, "connectome-unavailable"),
            (self.replay_segment_ended, "replay-segment-ended"),
        ]
        .into_iter()
        .fold((0, ""), |best, candidate| {
            if candidate.0 > best.0 {
                candidate
            } else {
                best
            }
        })
        .1
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CensorReason {
    BoundaryChange,
    SourceUnavailable,
    NonMonotonic,
    ObservationGap,
    ConnectomeUnavailable,
    ReplaySegmentEnded,
}

impl CensorReason {
    fn as_str(self) -> &'static str {
        match self {
            Self::BoundaryChange => "boundary-change",
            Self::SourceUnavailable => "source-unavailable",
            Self::NonMonotonic => "non-monotonic-observation",
            Self::ObservationGap => "observation-gap",
            Self::ConnectomeUnavailable => "connectome-unavailable",
            Self::ReplaySegmentEnded => "replay-segment-ended",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AssociativeSurvivalStatus {
    pub dataset: String,
    pub circuit_neurons: u64,
    pub circuit_edges: u64,
    pub samples: u64,
    pub censored: u64,
    pub censored_by_reason: AssociativeCensorReasons,
    pub dominant_censor_reason: String,
    pub predicted_risk_q: Option<u16>,
    pub model_brier_q: Option<u16>,
    pub baseline_brier_q: Option<u16>,
    pub blocker: String,
}

#[derive(Debug, Clone)]
struct Window {
    started: u64,
    code: [usize; ACTIVE],
    prediction: f32,
    baseline: f32,
    incident: bool,
}

#[derive(Debug, Clone)]
pub struct AssociativeSurvival {
    weights: [f32; CELLS],
    base: f32,
    pending: Option<Window>,
    boundary: Option<(u64, u64, u64, u64, u16, usize)>,
    last: Option<(u64, u64)>,
    model_error: f64,
    baseline_error: f64,
    status: AssociativeSurvivalStatus,
}

impl Default for AssociativeSurvival {
    fn default() -> Self {
        let available = super::malecns_circuit::initialize();
        Self {
            weights: [0.5; CELLS],
            base: 0.5,
            pending: None,
            boundary: None,
            last: None,
            model_error: 0.0,
            baseline_error: 0.0,
            status: AssociativeSurvivalStatus {
                dataset: super::malecns_circuit::DATASET.into(),
                circuit_neurons: if available { 2112 } else { 0 },
                circuit_edges: if available {
                    super::malecns_circuit::EDGE_COUNT as u64
                } else {
                    0
                },
                ..Default::default()
            },
        }
    }
}

impl AssociativeSurvival {
    pub fn status(&self) -> AssociativeSurvivalStatus {
        self.status.clone()
    }

    /// End an offline replay segment without teaching across its unobserved
    /// boundary. Live observation paths do not need to call this.
    pub fn end_replay_segment(&mut self) {
        self.censor(CensorReason::ReplaySegmentEnded);
    }

    /// One prediction is scored before training, once per non-overlapping
    /// horizon. Missing coverage censors the window rather than teaching calm.
    pub fn observe(&mut self, world: &WorldStateSnapshot, now: u64, fresh: bool, incident: bool) {
        let id = world.identity;
        let values = world.features.values();
        let boundary = (
            id.daemon_epoch,
            id.session_revision,
            id.capability_revision,
            id.workload_id,
            world.features.schema_version,
            values.len(),
        );
        if self.boundary != Some(boundary) {
            let mut prior_status = self.status.clone();
            if self.pending.is_some() {
                prior_status.censored = prior_status.censored.saturating_add(1);
                prior_status
                    .censored_by_reason
                    .record(CensorReason::BoundaryChange);
            }
            *self = Self::default();
            self.status.censored = prior_status.censored;
            self.status.censored_by_reason = prior_status.censored_by_reason;
            self.status.dominant_censor_reason =
                self.status.censored_by_reason.dominant().to_string();
            self.boundary = Some(boundary);
        }
        if !fresh
            || id.sleeping
            || id.kill_switch
            || values.is_empty()
            || values.iter().any(|v| !v.is_finite())
        {
            self.censor(CensorReason::SourceUnavailable);
            self.last = None;
            return;
        }
        if let Some((revision, time)) = self.last {
            if id.revision <= revision || now <= time {
                self.censor(CensorReason::NonMonotonic);
                return;
            }
            if now - time > MAX_GAP_MS {
                self.censor(CensorReason::ObservationGap);
            }
        }
        self.last = Some((id.revision, now));
        if let Some(window) = self.pending.as_mut() {
            if now - window.started <= HORIZON_MS {
                window.incident |= incident;
            }
        }
        if self
            .pending
            .as_ref()
            .is_some_and(|w| now - w.started >= HORIZON_MS)
        {
            let window = self.pending.take().expect("checked window");
            let outcome = f32::from(u8::from(window.incident));
            self.model_error += f64::from((window.prediction - outcome).powi(2));
            self.baseline_error += f64::from((window.baseline - outcome).powi(2));
            self.status.samples = self.status.samples.saturating_add(1);
            for index in window.code {
                self.weights[index] =
                    (self.weights[index] + 0.1 * (outcome - window.prediction)).clamp(0.0, 1.0);
            }
            self.base += 0.1 * (outcome - self.base);
            self.status.model_brier_q =
                Some(quantize(self.model_error / self.status.samples as f64));
            self.status.baseline_brier_q =
                Some(quantize(self.baseline_error / self.status.samples as f64));
        }
        self.status.blocker = if self.status.samples < 32 {
            "shadow-insufficient-samples"
        } else {
            "shadow-no-actuation-authority"
        }
        .into();
        // Do not start a forecast with an incident already visible: predicting
        // that same incident would leak its label into the input.
        if self.pending.is_none() && !incident {
            let Some(code) = sparse_code(values) else {
                self.censor(CensorReason::ConnectomeUnavailable);
                return;
            };
            let prediction = code.iter().map(|&i| self.weights[i]).sum::<f32>() / ACTIVE as f32;
            self.status.predicted_risk_q = Some(quantize(f64::from(prediction)));
            self.pending = Some(Window {
                started: now,
                code,
                prediction,
                baseline: self.base,
                incident: false,
            });
        } else if self.pending.is_none() {
            self.status.predicted_risk_q = None;
            self.status.blocker = "incident-already-active".into();
        }
    }

    fn censor(&mut self, reason: CensorReason) {
        if self.pending.take().is_some() {
            self.status.censored = self.status.censored.saturating_add(1);
            self.status.censored_by_reason.record(reason);
            self.status.dominant_censor_reason =
                self.status.censored_by_reason.dominant().to_string();
        }
        self.status.predicted_risk_q = None;
        self.status.blocker = reason.as_str().into();
    }
}

fn quantize(value: f64) -> u16 {
    (value.clamp(0.0, 1.0) * 10_000.0).round() as u16
}

/// Eight readout winners from the measured graph, evaluated only when opening
/// a forecast (at most once per complete horizon during continuous coverage).
fn sparse_code(values: &[f32]) -> Option<[usize; ACTIVE]> {
    Some(winners(&super::malecns_circuit::encode(values)?))
}

/// The readout population for an MBON output: the `ACTIVE` most active cells,
/// most active first, ties resolved by cell index.
///
/// Split out of [`sparse_code`] so [`crate::engine::janelia_runtime`] reads the
/// same code out of the same graph instead of rolling a second winner-take-all.
/// The selection itself is unchanged.
pub(crate) fn winners(outputs: &[f32; CELLS]) -> [usize; ACTIVE] {
    let mut winners = [(f32::NEG_INFINITY, 0); ACTIVE];
    for (cell, score) in outputs.iter().copied().enumerate() {
        if let Some(position) = winners.iter().position(|(old, _)| score > *old) {
            for i in (position + 1..ACTIVE).rev() {
                winners[i] = winners[i - 1];
            }
            winners[position] = (score, cell);
        }
    }
    winners.map(|(_, index)| index)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::world_state::{FeatureStore, WorldIdentity};

    fn world(revision: u64) -> WorldStateSnapshot {
        WorldStateSnapshot::new(
            WorldIdentity {
                daemon_epoch: 1,
                revision,
                capability_revision: 1,
                ..Default::default()
            },
            0,
            FeatureStore::try_new(1, vec![0.2, 0.8, 0.1, 0.0]).unwrap(),
        )
        .unwrap()
    }

    #[test]
    fn scores_forecast_before_learning_and_never_calls_it_causal() {
        let mut model = AssociativeSurvival::default();
        for n in 0..=6 {
            model.observe(&world(n + 1), n * 5_000, true, n == 4);
        }
        let status = model.status();
        assert_eq!(status.samples, 1);
        assert_eq!(status.model_brier_q, Some(2_500));
        assert_eq!(status.baseline_brier_q, Some(2_500));
        assert_eq!(status.blocker, "shadow-insufficient-samples");
    }

    #[test]
    fn missing_gap_sleep_and_identity_censor_without_negative_learning() {
        for mode in 0..4 {
            let mut model = AssociativeSurvival::default();
            model.observe(&world(1), 0, true, false);
            let mut next = world(2);
            if mode == 2 {
                next.identity.sleeping = true;
            }
            if mode == 3 {
                next.identity.capability_revision = 2;
            }
            model.observe(
                &next,
                if mode == 1 { 30_000 } else { 1_000 },
                mode != 0,
                false,
            );
            assert_eq!(model.status().samples, 0);
            assert_eq!(model.status().censored, 1);
        }
    }

    #[test]
    fn censorship_is_typed_and_reconciles_with_the_total() {
        let mut model = AssociativeSurvival::default();
        model.observe(&world(1), 0, true, false);
        model.observe(&world(2), 1_000, false, false);

        model.observe(&world(3), 2_000, true, false);
        model.observe(&world(3), 3_000, true, false);

        model.observe(&world(4), 4_000, true, false);
        model.observe(&world(5), 10_000, true, false);

        model.observe(&world(6), 11_000, true, false);
        let mut changed = world(7);
        changed.identity.capability_revision = 2;
        model.observe(&changed, 12_000, true, false);

        let status = model.status();
        assert_eq!(status.censored, status.censored_by_reason.total());
        assert_eq!(status.censored_by_reason.source_unavailable, 1);
        assert_eq!(status.censored_by_reason.non_monotonic, 1);
        assert_eq!(status.censored_by_reason.observation_gap, 1);
        assert_eq!(status.censored_by_reason.boundary_change, 1);
        assert_eq!(status.dominant_censor_reason, "boundary-change");
    }

    #[test]
    fn duplicate_observations_and_existing_incidents_do_not_train() {
        let mut model = AssociativeSurvival::default();
        model.observe(&world(1), 0, true, false);
        model.observe(&world(1), 30_000, true, true);
        assert_eq!(model.status().samples, 0);
        for n in 2..10 {
            model.observe(&world(n), n * 5_000, true, true);
        }
        assert_eq!(model.status().samples, 0);
    }

    #[test]
    fn sparse_code_is_deterministic_unique_and_bounded() {
        assert!(super::super::malecns_circuit::initialize());
        let a = sparse_code(&[0.2, 0.8, -0.3]).unwrap();
        assert_eq!(Some(a), sparse_code(&[0.2, 0.8, -0.3]));
        for (n, value) in a.iter().enumerate() {
            assert!(*value < CELLS);
            assert!(!a[..n].contains(value));
        }
    }

    #[test]
    fn contextual_replay_beats_base_rate_without_action_authority() {
        let mut model = AssociativeSurvival::default();
        let mut revision = 0;
        for episode in 0..80 {
            let harmful = episode % 2 == 0;
            for step in 0..=6 {
                revision += 1;
                let mut observation = world(revision);
                observation.features = FeatureStore::try_new(
                    1,
                    if harmful {
                        vec![0.9, 0.0, 0.1, 0.8]
                    } else {
                        vec![0.0, 0.9, 0.8, 0.1]
                    },
                )
                .unwrap();
                model.observe(
                    &observation,
                    episode * 35_000 + step * 5_000,
                    true,
                    harmful && step == 6,
                );
            }
            // Separate replay segments must not score an unobserved gap.
            model.end_replay_segment();
        }
        let status = model.status();
        assert_eq!(status.samples, 80);
        assert!(status.model_brier_q.unwrap() < status.baseline_brier_q.unwrap());
        assert!(std::mem::size_of::<AssociativeSurvival>() < 2_048);
    }
}

//! Off-cycle TypeSafe Gold distill. Never runs on the decision/actuation path.

use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError, TrySendError};
use std::thread::{self, JoinHandle};

use apollo_engine::engine::gold_distill::DistillEpisodeState;
use apollo_engine::engine::gold_distill_client::{self, DistillClientError};
use apollo_engine::engine::telemetry_medallion::{ResolvedActuatorEvidence, TelemetryMedallion};
use apollo_engine::engine::types::RuntimeMetrics;

struct DistillJob {
    evidence: ResolvedActuatorEvidence,
    state: DistillEpisodeState,
}

struct DistillDone {
    evidence: ResolvedActuatorEvidence,
    features: Result<apollo_engine::engine::gold_distill::GoldDistillFeatures, DistillClientError>,
}

pub(super) struct GoldDistillRuntime {
    job_tx: Option<SyncSender<DistillJob>>,
    done_rx: Receiver<DistillDone>,
    _worker: Option<JoinHandle<()>>,
    in_flight: bool,
}

impl GoldDistillRuntime {
    pub(super) fn new() -> Self {
        let (job_tx, job_rx) = mpsc::sync_channel::<DistillJob>(1);
        let (done_tx, done_rx) = mpsc::sync_channel::<DistillDone>(1);
        let worker = thread::Builder::new()
            .name("apollo-gold-distill".to_string())
            .spawn(move || {
                while let Ok(job) = job_rx.recv() {
                    let features = gold_distill_client::label_episode(&job.state);
                    if done_tx
                        .send(DistillDone {
                            evidence: job.evidence,
                            features,
                        })
                        .is_err()
                    {
                        break;
                    }
                }
            })
            .ok();
        Self {
            job_tx: Some(job_tx),
            done_rx,
            _worker: worker,
            in_flight: false,
        }
    }

    pub(super) fn prepare(&mut self, medallion: &mut TelemetryMedallion) {
        if gold_distill_client::key_available() {
            medallion.arm_gold_distill();
        } else {
            medallion.disarm_gold_distill();
            self.in_flight = false;
        }
    }

    pub(super) fn tick(&mut self, medallion: &mut TelemetryMedallion, metrics: &RuntimeMetrics) {
        if !gold_distill_client::key_available() {
            return;
        }

        match self.done_rx.try_recv() {
            Ok(done) => {
                self.in_flight = false;
                let features = done.features.ok();
                medallion.admit_labeled(done.evidence, features);
            }
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => {
                self.in_flight = false;
            }
        }

        if self.in_flight {
            return;
        }
        let Some(tx) = self.job_tx.as_ref() else {
            return;
        };
        let Some(evidence) = medallion.take_pending_distill() else {
            return;
        };
        let job = DistillJob {
            state: episode_state(&evidence, metrics),
            evidence,
        };
        match tx.try_send(job) {
            Ok(()) => self.in_flight = true,
            Err(TrySendError::Full(job)) => {
                medallion.admit_labeled(job.evidence, None);
            }
            Err(TrySendError::Disconnected(job)) => {
                medallion.admit_labeled(job.evidence, None);
                self.job_tx = None;
            }
        }
    }
}

fn episode_state(
    evidence: &ResolvedActuatorEvidence,
    metrics: &RuntimeMetrics,
) -> DistillEpisodeState {
    let ram_occupancy = if metrics.ram_total_bytes == 0 {
        evidence.context_before.used_ram_fraction
    } else {
        metrics.ram_used_bytes as f64 / metrics.ram_total_bytes as f64
    };
    DistillEpisodeState {
        action_key: evidence.action_key.clone(),
        target: evidence.target.clone(),
        foreground: metrics
            .foreground_app
            .as_ref()
            .map(|app| app.name.clone())
            .unwrap_or_default(),
        matcher_who: metrics.reflex_match.who.clone(),
        matcher_kind: metrics.reflex_match.act.clone(),
        matcher_lane: metrics.reflex_match.lane.clone(),
        expected_utility: Some(metrics.last_episode_predicted_gain),
        measured_utility: Some(evidence.net_utility_delta),
        memory_pressure: metrics.memory_pressure,
        ram_occupancy,
        compressor_occupancy: metrics.compressed_memory_ratio,
        swap_bytes: metrics.swap_used_bytes,
        media_active: evidence.context_before.user_audio_active
            || evidence.context_before.user_call_in_progress,
        target_present_after: evidence.target_present_after,
        confounder_count: evidence.confounder_count,
    }
}

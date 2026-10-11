//! Off-cycle Gold distill worker. Never runs on the decision/actuation path.
//! Cloud labels if a key is present. Otherwise [`gold_distill::local_features`]
//! fills the same compose-in-code surface. HTTP failure stays unlabeled.

use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError, TrySendError};
use std::thread::{self, JoinHandle};

use apollo_engine::engine::gold_distill::{self, DistillEpisodeState};
use apollo_engine::engine::gold_distill_client::{self, DistillClientError};
use apollo_engine::engine::telemetry_medallion::{ResolvedActuatorEvidence, TelemetryMedallion};
use apollo_engine::engine::types::RuntimeMetrics;

struct DistillJob {
    evidence: ResolvedActuatorEvidence,
    state: DistillEpisodeState,
    persisted: bool,
}

struct DistillDone {
    evidence: ResolvedActuatorEvidence,
    features: Result<apollo_engine::engine::gold_distill::GoldDistillFeatures, DistillClientError>,
    persisted: bool,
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
                            persisted: job.persisted,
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
        medallion.arm_gold_distill();
    }

    pub(super) fn tick(&mut self, medallion: &mut TelemetryMedallion, _metrics: &RuntimeMetrics) {
        match self.done_rx.try_recv() {
            Ok(done) => {
                self.in_flight = false;
                let features = done.features.ok();
                if done.persisted {
                    medallion.admit_persisted_label(done.evidence.id, features);
                } else {
                    medallion.admit_labeled(done.evidence, features);
                }
            }
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => {
                self.in_flight = false;
            }
        }

        if self.in_flight {
            return;
        }
        let (evidence, persisted) = if let Some(evidence) = medallion.take_pending_distill() {
            (evidence, false)
        } else if let Some(evidence) = medallion.take_unlabeled_stored_gold() {
            (evidence, true)
        } else {
            return;
        };
        let state = episode_state(&evidence);
        if !gold_distill_client::key_available() {
            let features = gold_distill::local_features(&state);
            if persisted {
                medallion.admit_persisted_label(evidence.id, Some(features));
            } else {
                medallion.admit_labeled(evidence, Some(features));
            }
            return;
        }
        let Some(tx) = self.job_tx.as_ref() else {
            if persisted {
                medallion.forget_gold_distill_seen(evidence.id);
            } else {
                medallion.admit_labeled(evidence, None);
            }
            return;
        };
        let job = DistillJob {
            state,
            evidence,
            persisted,
        };
        match tx.try_send(job) {
            Ok(()) => self.in_flight = true,
            Err(TrySendError::Full(job)) => {
                if job.persisted {
                    medallion.forget_gold_distill_seen(job.evidence.id);
                } else {
                    medallion.admit_labeled(job.evidence, None);
                }
            }
            Err(TrySendError::Disconnected(job)) => {
                if job.persisted {
                    medallion.forget_gold_distill_seen(job.evidence.id);
                } else {
                    medallion.admit_labeled(job.evidence, None);
                }
                self.job_tx = None;
            }
        }
    }
}

fn episode_state(evidence: &ResolvedActuatorEvidence) -> DistillEpisodeState {
    // Distill runs after the empirical window has closed, sometimes after a
    // daemon restart. Its label must therefore be a pure function of the
    // captured episode. Reading live RuntimeMetrics here used to let a later
    // foreground app, pressure change or swap state relabel old Gold.
    // Foreground/matcher names are intentionally left unused until they are
    // captured at the causal boundary; a missing historical name is safer than
    // inventing agreement from the current user session.
    DistillEpisodeState {
        action_key: evidence.action_key.clone(),
        target: evidence.target.clone(),
        foreground: String::new(),
        matcher_who: String::new(),
        matcher_kind: String::new(),
        matcher_lane: String::new(),
        expected_utility: Some(evidence.attribution.predicted_gain),
        measured_utility: Some(evidence.net_utility_delta),
        memory_pressure: evidence.context_before.memory_pressure,
        ram_occupancy: evidence.context_before.used_ram_fraction,
        compressor_occupancy: evidence.context_before.compressor_pressure,
        swap_bytes: evidence.context_before.swap_used_bytes.unwrap_or(u64::MAX),
        media_active: evidence.context_before.user_audio_active
            || evidence.context_before.user_call_in_progress,
        target_present_after: evidence.target_present_after,
        confounder_count: evidence.confounder_count,
    }
}

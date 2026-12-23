//! Off-cycle Gold distill worker. Never runs on the decision/actuation path.
//! Cloud labels if a key is present. Otherwise [`gold_distill::local_features`]
//! fills the same compose-in-code surface. HTTP failure stays unlabeled.

use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError, TrySendError};
use std::thread::{self, JoinHandle};

use apollo_engine::engine::gold_distill::{self, DistillEpisodeState};
use apollo_engine::engine::gold_distill_client::{self, DistillClientError};
use apollo_engine::engine::telemetry_medallion::{ResolvedActuatorEvidence, TelemetryMedallion};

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

    pub(super) fn tick(&mut self, medallion: &mut TelemetryMedallion) {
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
        // RLCD learns `apollo_utility`. The objective delta is a different
        // question; using it here labeled a harmful lesson as a tie, or opened
        // training for a zero utility that RLCD counts as ineffective mass.
        measured_utility: Some(evidence.utility.apollo_utility),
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

#[cfg(test)]
mod tests {
    use super::episode_state;
    use apollo_engine::engine::gold_distill::local_features;
    use apollo_engine::engine::installation_identity::InstallationId;
    use apollo_engine::engine::model_calibration::CalibrationProvenance;
    use apollo_engine::engine::telemetry_medallion::{
        ActuatorEpisodeContext, ActuatorFamily, ActuatorObjective, DecisionAttribution,
        EvidenceProvenance, EvidenceTier, HardwareRegime, ResolvedActuatorEvidence,
        UtilityDecomposition, WorldStateDelta,
    };

    fn evidence(net_utility_delta: f64, apollo_utility: f64) -> ResolvedActuatorEvidence {
        ResolvedActuatorEvidence {
            id: 1,
            decision_id: None,
            family: ActuatorFamily::Boost,
            objective: ActuatorObjective::Responsiveness,
            action_key: "boost:Editor".to_string(),
            target: "Editor".to_string(),
            workload: "idle".to_string(),
            issued_cycle: 1,
            resolved_cycle: 4,
            resolved_timestamp_unix: 1,
            hardware_regime: HardwareRegime::default(),
            installation_id: InstallationId::default(),
            horizon_cycles: 3,
            tier: EvidenceTier::Gold,
            provenance: EvidenceProvenance::ObservedLocal,
            quality: 0.93,
            raw_utility_delta: net_utility_delta,
            counterfactual_delta: 0.0,
            net_utility_delta,
            attribution: DecisionAttribution::default(),
            calibration_provenance: CalibrationProvenance::default(),
            world_model_bellman_target: None,

            world_model_state_prediction_error: None,
            learning_details: None,
            utility: UtilityDecomposition {
                apollo_utility,
                ..UtilityDecomposition::default()
            },
            perceptual_latency_improvement: 0.0,
            net_state_delta: WorldStateDelta::default(),
            context_before: ActuatorEpisodeContext {
                valid: true,
                memory_pressure: 0.19,
                used_ram_fraction: 0.36,
                swap_used_bytes: Some(0),
                ..ActuatorEpisodeContext::default()
            },
            effective: apollo_utility > 0.0,
            confounder_count: 0,
            target_present_after: None,
            gold_distill: None,
        }
    }

    #[test]
    fn distill_follows_the_utility_rlcd_learns() {
        let harmful = local_features(&episode_state(&evidence(0.0, -0.25)));
        assert!(harmful.measurement_loud);
        assert!(!harmful.is_unused());
        assert!(harmful.decision().admit_gold);

        let objective_only = local_features(&episode_state(&evidence(-0.25, 0.0)));
        assert!(!objective_only.measurement_loud);
        assert!(objective_only.is_unused());
    }
}

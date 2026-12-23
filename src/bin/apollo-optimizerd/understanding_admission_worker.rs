//! Committed-generation verification takes filesystem I/O and must never
//! deserialize cognitive bundles in the latency-critical daemon cycle.
//! This isolated, bounded worker only issues observational inference receipts;
//! applying them still requires current RSI, Core, source and scope gates.

use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, SyncSender};

use apollo_engine::engine::cognitive_generation::{GenerationStore, UnderstandingAdmissionReceipt};
use apollo_engine::engine::machine_understanding::ObservationAdmissionProposal;
use apollo_engine::engine::rsi::GenerationId;

const MAX_PROPOSALS_PER_REQUEST: usize = 8;

struct AdmissionRequest {
    root: PathBuf,
    rsi: GenerationId,
    cognitive: GenerationId,
    proposals: Vec<ObservationAdmissionProposal>,
}

pub struct AdmissionResult {
    pub rsi: GenerationId,
    pub cognitive: GenerationId,
    pub receipts: Vec<UnderstandingAdmissionReceipt>,
}

pub struct UnderstandingAdmissionWorker {
    request: Option<SyncSender<AdmissionRequest>>,
    result: Receiver<AdmissionResult>,
}

impl UnderstandingAdmissionWorker {
    pub fn new() -> Self {
        let (request_tx, request_rx) = mpsc::sync_channel::<AdmissionRequest>(1);
        let (result_tx, result_rx) = mpsc::sync_channel(1);
        let request = if std::thread::Builder::new()
            .name("apollo-understanding-owner-verify".into())
            .spawn(move || {
                while let Ok(request) = request_rx.recv() {
                    let receipts = GenerationStore::open(&request.root)
                        .map(|store| {
                            let now_ns =
                                apollo_engine::engine::daemon_helpers::shared_host_monotonic_ns()
                                    .unwrap_or(0);
                            store.issue_observational_batch(
                                request.rsi,
                                request.cognitive,
                                &request.proposals,
                                now_ns,
                            )
                        })
                        .unwrap_or_default();
                    // Never block the worker if the daemon is too pressured
                    // to consume a prior result; dropping is fail-closed.
                    let _ = result_tx.try_send(AdmissionResult {
                        rsi: request.rsi,
                        cognitive: request.cognitive,
                        receipts,
                    });
                }
            })
            .is_ok()
        {
            Some(request_tx)
        } else {
            None
        };
        Self {
            request,
            result: result_rx,
        }
    }

    pub fn submit(
        &self,
        root: PathBuf,
        rsi: GenerationId,
        cognitive: GenerationId,
        proposals: Vec<ObservationAdmissionProposal>,
    ) -> bool {
        !proposals.is_empty()
            && proposals.len() <= MAX_PROPOSALS_PER_REQUEST
            && self.request.as_ref().is_some_and(|channel| {
                channel
                    .try_send(AdmissionRequest {
                        root,
                        rsi,
                        cognitive,
                        proposals,
                    })
                    .is_ok()
            })
    }

    pub fn poll(&self) -> Option<AdmissionResult> {
        self.result.try_recv().ok()
    }
}

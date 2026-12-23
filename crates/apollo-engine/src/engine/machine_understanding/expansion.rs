//! Optional, bounded investigation of *existing* technical observations.
//! A worker result is a derived hypothesis, never an authorization to add a
//! sensor, run a command, promote a model or execute an action.

use std::collections::BTreeMap;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::thread;
use std::time::Instant;

use super::declarative::{ExpansionError, ExpansionManifest, NumericSample, Transform};
use super::types::{
    CoverageGap, DescriptorId, EntityId, FactId, FactValue, GroundedClaim,
    MachineUnderstandingSnapshot, ObservationQuality, SourceId, SourceStatus,
    UnderstandingIdentity, Unit, DESC_APOLLO_CYCLE, DESC_PRESSURE,
};

const MAX_JOB_INPUTS: usize = 8;
const MAX_JOB_LIFETIME_NS: u64 = 5_000_000_000;

#[derive(Debug, Clone)]
pub struct ExpansionResearchJob {
    pub id: u64,
    pub entity: EntityId,
    pub source_fact: FactId,
    pub source_sequence: u64,
    pub identity: UnderstandingIdentity,
    pub source: SourceId,
    pub source_generation: u64,
    pub issued_ns: u64,
    pub manifest: ExpansionManifest,
    pub inputs: Vec<Option<NumericSample>>,
    pub registered_units: BTreeMap<DescriptorId, Unit>,
    pub prior_ema: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResearchSubmit {
    Started,
    ReplacedPending,
    Rejected,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResearchTerminal {
    Completed,
    Rejected,
    Cancelled,
}

#[derive(Debug, Clone)]
pub struct ResearchCompletion {
    pub id: u64,
    pub entity: EntityId,
    pub source_fact: FactId,
    pub source_sequence: u64,
    pub issued_ns: u64,
    pub manifest: ExpansionManifest,
    pub identity: UnderstandingIdentity,
    pub source: SourceId,
    pub source_generation: u64,
    pub terminal: ResearchTerminal,
    pub result: Option<NumericSample>,
    pub elapsed_us: u64,
}

#[derive(Debug, Default, Clone, Copy)]
pub struct ResearchCounters {
    pub submitted: u64,
    pub completed: u64,
    pub rejected: u64,
    pub cancelled: u64,
    pub replaced_pending: u64,
}

pub struct GapDetector;

impl GapDetector {
    /// Missing permission/unsupported collector is a diagnostic, NEVER a
    /// request to explore another data surface. Only poor prediction of an
    /// already-observed technical descriptor can open this investigation.
    pub fn observe(snapshot: &MachineUnderstandingSnapshot) -> Option<CoverageGap> {
        snapshot
            .forecast_scores
            .iter()
            .any(|score| {
                score.resolved >= 32
                    && score
                        .model_mae
                        .zip(score.best_simple_baseline_mae)
                        .is_some_and(|(model, baseline)| {
                            model.is_finite() && baseline.is_finite() && model >= baseline
                        })
            })
            .then_some(CoverageGap::LowPredictiveSupport)
    }
}

pub struct ExpansionPlanner;

impl ExpansionPlanner {
    pub fn propose(
        gap: CoverageGap,
        snapshot: &MachineUnderstandingSnapshot,
        now_ns: u64,
    ) -> Result<ExpansionResearchJob, ExpansionError> {
        if gap != CoverageGap::LowPredictiveSupport
            || now_ns == 0
            || snapshot.watermark_ns == 0
            || snapshot.watermark_ns > now_ns
            || now_ns.saturating_sub(snapshot.watermark_ns) > MAX_JOB_LIFETIME_NS
            || snapshot.identity.world.sleeping
            || snapshot.identity.world.kill_switch
            || !snapshot.self_model.optional_work_allowed
        {
            return Err(ExpansionError::UnauthorizedSource);
        }
        let claim = snapshot
            .query_claims
            .iter()
            .rev()
            .take(128)
            .find(|claim| {
                matches!(claim.descriptor, Some(DESC_PRESSURE | DESC_APOLLO_CYCLE))
                    && claim.quality == ObservationQuality::Direct
                    && claim.workload_id == Some(snapshot.identity.world.workload_id)
                    && claim.source.is_some_and(|source| {
                        matches!(
                            snapshot.coverage.get(&source),
                            Some(SourceStatus::Verified | SourceStatus::Partial)
                        )
                    })
                    && claim.observed_ns <= now_ns
                    && claim.observed_ns > 0
                    && claim.expires_host_ns > now_ns
                    && now_ns.saturating_sub(claim.observed_ns) < MAX_JOB_LIFETIME_NS
                    && matches!(claim.value, Some(FactValue::Scalar { .. }))
                    && claim.unit.is_some()
            })
            .ok_or(ExpansionError::UnauthorizedSource)?;
        Self::from_claim(snapshot.identity, claim, now_ns)
    }

    fn from_claim(
        identity: UnderstandingIdentity,
        claim: &GroundedClaim,
        now_ns: u64,
    ) -> Result<ExpansionResearchJob, ExpansionError> {
        let descriptor = claim.descriptor.ok_or(ExpansionError::InvalidGraph)?;
        let source = claim.source.ok_or(ExpansionError::UnauthorizedSource)?;
        let source_generation = claim
            .source_generation
            .ok_or(ExpansionError::UnauthorizedSource)?;
        let unit = claim.unit.ok_or(ExpansionError::InvalidGraph)?;
        let value = match claim.value {
            Some(FactValue::Scalar { value }) if value.is_finite() => value,
            _ => return Err(ExpansionError::InvalidGraph),
        };
        let threshold = match descriptor {
            DESC_PRESSURE => 0.55,
            DESC_APOLLO_CYCLE => 50.0,
            _ => return Err(ExpansionError::UnauthorizedSource),
        };
        // Research a different, typed representation from the existing EMA
        // predictor. It is only a binary *derived diagnostic*, not evidence
        // that crossing the threshold caused any observed effect.
        let manifest = ExpansionManifest {
            schema_version: 1,
            source,
            inputs: vec![descriptor],
            operations: vec![
                Transform::Input { index: 0 },
                Transform::CompareAbove { node: 0, threshold },
            ],
            output: 1,
            budget_us: 50,
        };
        let registered_units = BTreeMap::from([(descriptor, unit)]);
        manifest.validate(|id| registered_units.get(&id).copied())?;
        Ok(ExpansionResearchJob {
            id: claim.fact.map_or(1, |fact| fact.0).max(1),
            entity: claim.entity.ok_or(ExpansionError::UnauthorizedSource)?,
            source_fact: claim.fact.ok_or(ExpansionError::UnauthorizedSource)?,
            source_sequence: claim
                .source_sequence
                .ok_or(ExpansionError::UnauthorizedSource)?,
            identity,
            source,
            source_generation,
            issued_ns: now_ns,
            manifest,
            inputs: vec![Some(NumericSample { value, unit })],
            registered_units,
            prior_ema: Some(value),
        })
    }
}

/// At most ONE running and ONE replaceable pending job. All execution is on
/// a utility thread; the daemon tick never waits for a task to finish. A
/// cancelled epoch's output is discarded even if its thread finishes later.
#[derive(Default)]
pub struct ExpansionWorker {
    // Cancellation marks a running computation as unusable but retains its
    // slot until the thread exits. This prevents accidental parallelism.
    running: Option<(u64, Receiver<ResearchCompletion>, bool)>,
    pending: Option<ExpansionResearchJob>,
    counters: ResearchCounters,
}

impl ExpansionWorker {
    pub fn counters(&self) -> ResearchCounters {
        self.counters
    }

    pub fn submit(
        &mut self,
        job: ExpansionResearchJob,
        identity: UnderstandingIdentity,
        now_ns: u64,
        authorized: bool,
    ) -> ResearchSubmit {
        if !authorized || !Self::valid_scope(&job, identity, now_ns) {
            self.counters.rejected = self.counters.rejected.saturating_add(1);
            return ResearchSubmit::Rejected;
        }
        self.counters.submitted = self.counters.submitted.saturating_add(1);
        if self.running.is_some() {
            if self.pending.replace(job).is_some() {
                self.counters.replaced_pending = self.counters.replaced_pending.saturating_add(1);
                self.counters.cancelled = self.counters.cancelled.saturating_add(1);
            }
            ResearchSubmit::ReplacedPending
        } else {
            self.start(job);
            ResearchSubmit::Started
        }
    }

    fn valid_scope(
        job: &ExpansionResearchJob,
        identity: UnderstandingIdentity,
        now_ns: u64,
    ) -> bool {
        job.identity.shares_live_scope(&identity)
            && job.identity.world.workload_id == identity.world.workload_id
            && job.id > 0
            && job.entity.0 != 0
            && job.source_fact.0 != 0
            && job.source_sequence > 0
            && job.source.0 != 0
            && job.source_generation > 0
            && job.issued_ns > 0
            && job.issued_ns <= now_ns
            && now_ns.saturating_sub(job.issued_ns) <= MAX_JOB_LIFETIME_NS
            && !identity.world.sleeping
            && !identity.world.kill_switch
            && job.inputs.len() <= MAX_JOB_INPUTS
            && job.manifest.source == job.source
            && job.manifest.inputs.len() == job.inputs.len()
            && job
                .manifest
                .validate(|id| job.registered_units.get(&id).copied())
                .is_ok()
    }

    fn start(&mut self, job: ExpansionResearchJob) {
        let id = job.id;
        let (sender, receiver) = mpsc::sync_channel(1);
        let spawn = thread::Builder::new()
            .name("apollo-understanding-research".into())
            .stack_size(256 * 1024)
            .spawn(move || {
                let started = Instant::now();
                let evaluation = job
                    .manifest
                    .evaluate(&job.inputs, job.prior_ema, |descriptor| {
                        job.registered_units.get(&descriptor).copied()
                    });
                let elapsed_us = started.elapsed().as_micros().min(u128::from(u64::MAX)) as u64;
                let valid = elapsed_us <= u64::from(job.manifest.budget_us);
                let (terminal, result) = match evaluation {
                    Ok(Some(value)) if valid => (ResearchTerminal::Completed, Some(value)),
                    _ => (ResearchTerminal::Rejected, None),
                };
                let _ = sender.try_send(ResearchCompletion {
                    id,
                    entity: job.entity,
                    source_fact: job.source_fact,
                    source_sequence: job.source_sequence,
                    issued_ns: job.issued_ns,
                    manifest: job.manifest,
                    identity: job.identity,
                    source: job.source,
                    source_generation: job.source_generation,
                    terminal,
                    result,
                    elapsed_us,
                });
            });
        match spawn {
            Ok(_) => self.running = Some((id, receiver, false)),
            Err(_) => self.counters.rejected = self.counters.rejected.saturating_add(1),
        }
    }

    pub fn poll(
        &mut self,
        identity: UnderstandingIdentity,
        now_ns: u64,
        optional_allowed: bool,
    ) -> Option<ResearchCompletion> {
        if !optional_allowed || identity.world.kill_switch || identity.world.sleeping {
            self.cancel();
            return None;
        }
        let (_, receiver, already_cancelled) = self.running.as_ref()?;
        let already_cancelled = *already_cancelled;
        let completion = match receiver.try_recv() {
            Ok(completion) => completion,
            Err(TryRecvError::Empty) => return None,
            Err(TryRecvError::Disconnected) => {
                self.running = None;
                self.counters.rejected = self.counters.rejected.saturating_add(1);
                // A panicked/failed utility task must not strand the
                // latest-wins pending job or allow it to run out of order
                // after an unrelated later submission.
                if let Some(next) = self.pending.take() {
                    if Self::valid_scope(&next, identity, now_ns) {
                        self.start(next);
                    } else {
                        self.counters.cancelled = self.counters.cancelled.saturating_add(1);
                    }
                }
                return None;
            }
        };
        self.running = None;
        let scoped = !already_cancelled
            && completion.identity.shares_live_scope(&identity)
            && completion.identity.world.workload_id == identity.world.workload_id
            && completion.issued_ns <= now_ns
            && now_ns.saturating_sub(completion.issued_ns) <= MAX_JOB_LIFETIME_NS;
        let mut terminal = completion;
        if !scoped {
            terminal.terminal = ResearchTerminal::Cancelled;
            terminal.result = None;
            if !already_cancelled {
                self.counters.cancelled = self.counters.cancelled.saturating_add(1);
            }
        } else if terminal.terminal == ResearchTerminal::Rejected {
            self.counters.rejected = self.counters.rejected.saturating_add(1);
        } else {
            self.counters.completed = self.counters.completed.saturating_add(1);
        }
        if let Some(next) = self.pending.take() {
            if Self::valid_scope(&next, identity, now_ns) {
                self.start(next);
            } else {
                self.counters.cancelled = self.counters.cancelled.saturating_add(1);
            }
        }
        Some(terminal)
    }

    pub fn cancel(&mut self) {
        // Running work has no effects. Dropping the receiver means its late
        // completion cannot mutate the owner state. Do not spawn another job
        // until that worker has ended: the single-lane invariant is strict.
        if self.pending.take().is_some() {
            self.counters.cancelled = self.counters.cancelled.saturating_add(1);
        }
        if let Some((_, _, cancelled)) = self.running.as_mut() {
            if !*cancelled {
                *cancelled = true;
                self.counters.cancelled = self.counters.cancelled.saturating_add(1);
            }
        }
    }

    pub fn is_busy(&self) -> bool {
        self.running.is_some()
    }
}

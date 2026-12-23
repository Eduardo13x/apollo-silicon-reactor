//! Authentic *technical worker* begin/terminal evidence for the existing
//! read-only launchd collector. Not a human TaskId, host independence,
//! experimental no-action arm, or Core/Gold promotion pathway.

use std::collections::{BTreeSet, VecDeque};

use serde::{Deserialize, Serialize};

use super::runtime::ProducerPermit;
use super::types::{SourceId, UnderstandingIdentity, WorkloadClass};

pub const MAX_TECHNICAL_TERMINALS: usize = 32;
pub const MAX_TECHNICAL_ATTEMPTS: usize = 16;
pub const TECHNICAL_TASK_TTL_NS: u64 = 5_000_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TechnicalTaskCohort {
    Training,
    Heldout,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TechnicalTaskTerminalKind {
    Succeeded,
    Failed,
    Censored,
}

/// A technical worker's original monotonic stamps; a terminal is descriptive
/// across checkpoint restore and never carries its originating opaque permit.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TechnicalTaskTerminal {
    pub attempt_sequence: u64,
    pub source: SourceId,
    pub source_generation: u64,
    pub daemon_epoch: u64,
    pub workload_id: u64,
    pub cohort: TechnicalTaskCohort,
    pub worker_began_ns: u64,
    pub owner_issued_ns: u64,
    /// Absent for censored/missing terminal; never fabricated at retirement.
    pub worker_ended_ns: Option<u64>,
    pub terminal: TechnicalTaskTerminalKind,
    pub worker_elapsed_ms: Option<f64>,
    pub frozen_prediction_ms: Option<f64>,
    pub frozen_persistence_ms: Option<f64>,
    /// True only when owner issuance preceded an authentic worker terminal.
    pub prequential_scored: bool,
}

impl TechnicalTaskTerminal {
    pub fn valid_historical(&self) -> bool {
        let valid_number =
            |v: Option<f64>| v.is_none_or(|n| n.is_finite() && (0.0..=5000.0).contains(&n));
        if self.attempt_sequence == 0
            || self.source != SourceId(5)
            || self.source_generation == 0
            || self.daemon_epoch == 0
            || self.worker_began_ns == 0
            || self.owner_issued_ns < self.worker_began_ns
            || self.owner_issued_ns - self.worker_began_ns > TECHNICAL_TASK_TTL_NS
            || !valid_number(self.worker_elapsed_ms)
            || !valid_number(self.frozen_prediction_ms)
            || !valid_number(self.frozen_persistence_ms)
            || self.frozen_prediction_ms.is_some() != self.frozen_persistence_ms.is_some()
        {
            return false;
        }
        match self.terminal {
            TechnicalTaskTerminalKind::Censored => {
                self.worker_ended_ns.is_none()
                    && self.worker_elapsed_ms.is_none()
                    && !self.prequential_scored
            }
            TechnicalTaskTerminalKind::Succeeded | TechnicalTaskTerminalKind::Failed => {
                let Some(end) = self.worker_ended_ns else {
                    return false;
                };
                end > self.worker_began_ns
                    && end - self.worker_began_ns <= TECHNICAL_TASK_TTL_NS
                    // Restored descriptions cannot claim an optimistic
                    // elapsed time inconsistent with the original worker
                    // begin and terminal timestamps.
                    && self.worker_elapsed_ms.is_some_and(|elapsed| {
                        (elapsed - (end - self.worker_began_ns) as f64 / 1_000_000.0).abs()
                            <= 0.0001
                    })
                    && (!self.prequential_scored
                        || (self.terminal == TechnicalTaskTerminalKind::Succeeded
                            && self.frozen_prediction_ms.is_some()
                            && self.owner_issued_ns < end))
            }
        }
    }
}

pub(crate) fn valid_terminal_history(history: &[TechnicalTaskTerminal]) -> bool {
    let mut exact = BTreeSet::new();
    history.len() <= MAX_TECHNICAL_TERMINALS
        && history.iter().all(|report| {
            report.valid_historical()
                && exact.insert((
                    report.daemon_epoch,
                    report.source_generation,
                    report.attempt_sequence,
                    // New Arc with the same numeric generation can restart
                    // worker-local sequence numbers. Distinct original
                    // begin clocks disambiguate descriptive history only.
                    report.worker_began_ns,
                ))
        })
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct TechnicalTaskEvidence {
    pub actual_worker_begins: u16,
    pub real_succeeded: u16,
    pub real_failed: u16,
    pub censored: u16,
    pub pending: u16,
    pub heldout_prequential_scored: u16,
    pub heldout_model_mae_ms: Option<f64>,
    pub heldout_persistence_mae_ms: Option<f64>,
    pub restored_historical_only: u16,
    /// Transport failures, NOT measured worker failures or task outcomes.
    pub event_delivery_loss_count: u64,
    /// This only means the current bounded event transport reported no loss;
    /// it never attests completeness of real-world tasks or scan coverage.
    pub complete_event_stream: bool,
    pub technical_worker_provenance: bool,
    pub independent_human_tasks_verified: bool,
    pub independent_machine_origins_verified: bool,
    pub causal_no_action_verified: bool,
    pub net_benefit_verified: bool,
    pub core_authority: bool,
}

#[derive(Clone)]
struct Pending {
    permit: ProducerPermit,
    identity: UnderstandingIdentity,
    workload: WorkloadClass,
    summary: TechnicalTaskTerminal,
}

#[derive(Default)]
pub struct TechnicalTaskBook {
    pending: Option<Pending>,
    terminals: VecDeque<TechnicalTaskTerminal>,
    historical: Vec<TechnicalTaskTerminal>,
    attempts_this_scope: usize,
    last_attempt_sequence: u64,
    last_training_ms: Option<f64>,
    training_ema_ms: Option<f64>,
    training_count: u16,
    event_delivery_loss_count: u64,
    delivery_tainted: bool,
}

impl TechnicalTaskBook {
    /// Distinct exact permit, identity, workload, attempt, original worker
    /// clock, owner clock and source generation are intentionally separate.
    /// Grouping them into a permissive mutable context would weaken the
    /// caller's obligation to present the original independent receipts.
    #[allow(clippy::too_many_arguments)]
    pub fn begin(
        &mut self,
        permit: &ProducerPermit,
        identity: UnderstandingIdentity,
        workload: WorkloadClass,
        sequence: u64,
        worker_began_ns: u64,
        owner_issued_ns: u64,
        source_generation: u64,
    ) -> bool {
        if self.delivery_tainted
            || self.attempts_this_scope >= MAX_TECHNICAL_ATTEMPTS
            || sequence <= self.last_attempt_sequence
            || sequence == 0
            || worker_began_ns == 0
            || worker_began_ns > owner_issued_ns
            || owner_issued_ns - worker_began_ns > TECHNICAL_TASK_TTL_NS
        {
            return false;
        }
        // Original worker sequence advances at dequeue, including a worker
        // whose Begin/Terminal never reached the owner. Never shift reserved
        // chronological cohorts by silently accepting a missing sequence.
        // A fresh producer scope may legitimately start at any sequence:
        // its Arc was authorized after earlier jobs on the same worker.
        if self.last_attempt_sequence > 0
            && sequence != self.last_attempt_sequence.saturating_add(1)
        {
            self.mark_event_delivery_loss(sequence.saturating_sub(self.last_attempt_sequence + 1));
            return false;
        }
        // If a worker's previous terminal was never delivered, its assigned
        // slot remains an explicit censored denominator, not a lost failure.
        self.censor_pending();
        let frozen_prediction_ms = (self.training_count >= 2)
            .then_some(self.training_ema_ms)
            .flatten();
        let frozen_persistence_ms = (self.training_count >= 2)
            .then_some(self.last_training_ms)
            .flatten();
        let summary = TechnicalTaskTerminal {
            attempt_sequence: sequence,
            source: SourceId(5),
            source_generation,
            daemon_epoch: identity.world.daemon_epoch,
            workload_id: identity.world.workload_id,
            cohort: if self.attempts_this_scope < MAX_TECHNICAL_ATTEMPTS / 2 {
                TechnicalTaskCohort::Training
            } else {
                TechnicalTaskCohort::Heldout
            },
            worker_began_ns,
            owner_issued_ns,
            worker_ended_ns: None,
            terminal: TechnicalTaskTerminalKind::Censored,
            worker_elapsed_ms: None,
            frozen_prediction_ms,
            frozen_persistence_ms,
            prequential_scored: false,
        };
        self.attempts_this_scope += 1;
        self.last_attempt_sequence = sequence;
        self.pending = Some(Pending {
            permit: permit.clone(),
            identity,
            workload,
            summary,
        });
        true
    }

    /// All receipt fields are independently checked against the frozen Begin
    /// and current Arc; no alternate caller authority is inferred.
    #[allow(clippy::too_many_arguments)]
    pub fn finish(
        &mut self,
        permit: &ProducerPermit,
        identity: UnderstandingIdentity,
        workload: WorkloadClass,
        sequence: u64,
        worker_ended_ns: u64,
        owner_received_ns: u64,
        failed: bool,
    ) -> bool {
        if self.delivery_tainted {
            return false;
        }
        let Some(pending) = self.pending.as_ref() else {
            return false;
        };
        if !pending.permit.same_instance(permit)
            || pending.workload != workload
            || pending.identity.world.daemon_epoch != identity.world.daemon_epoch
            || pending.identity.world.workload_id != identity.world.workload_id
            || !pending.identity.shares_live_scope(&identity)
            || sequence != pending.summary.attempt_sequence
            || worker_ended_ns <= pending.summary.worker_began_ns
            || worker_ended_ns > owner_received_ns
            || worker_ended_ns - pending.summary.worker_began_ns > TECHNICAL_TASK_TTL_NS
        {
            return false;
        }
        let mut summary = self
            .pending
            .take()
            .expect("matched task was pending")
            .summary;
        let elapsed_ms = (worker_ended_ns - summary.worker_began_ns) as f64 / 1_000_000.0;
        summary.worker_ended_ns = Some(worker_ended_ns);
        summary.worker_elapsed_ms = Some(elapsed_ms);
        summary.terminal = if failed {
            TechnicalTaskTerminalKind::Failed
        } else {
            TechnicalTaskTerminalKind::Succeeded
        };
        summary.prequential_scored = !failed
            && summary.frozen_prediction_ms.is_some()
            && summary.owner_issued_ns < worker_ended_ns;
        if !failed && summary.cohort == TechnicalTaskCohort::Training {
            // An outcome from training can inform *future* starts only; never
            // feed reserved heldout or recompute a frozen issued forecast.
            self.training_ema_ms = Some(
                self.training_ema_ms
                    .map_or(elapsed_ms, |prior| 0.3 * elapsed_ms + 0.7 * prior),
            );
            self.last_training_ms = Some(elapsed_ms);
            self.training_count = self.training_count.saturating_add(1);
        }
        self.push_terminal(summary);
        true
    }

    pub fn censor_pending(&mut self) -> bool {
        if let Some(pending) = self.pending.take() {
            self.push_terminal(pending.summary);
            true
        } else {
            false
        }
    }

    /// Report a bounded-worker-channel loss, not a real task terminal.
    /// Fail closed for this entire producer scope: the lost Begin or END
    /// could be a reserved holdout failure, so surviving completed examples
    /// cannot prove an unbiased or complete prospective denominator.
    pub fn mark_event_delivery_loss(&mut self, count: u64) {
        if count == 0 {
            return;
        }
        self.event_delivery_loss_count = self.event_delivery_loss_count.saturating_add(count);
        self.delivery_tainted = true;
        self.censor_pending();
        self.last_training_ms = None;
        self.training_ema_ms = None;
        self.training_count = 0;
    }

    pub fn expire(&mut self, now_ns: u64) {
        if self.pending.as_ref().is_some_and(|pending| {
            now_ns.saturating_sub(pending.summary.worker_began_ns) > TECHNICAL_TASK_TTL_NS
        }) {
            self.censor_pending();
        }
    }

    pub fn reset_scope(&mut self) {
        self.censor_pending();
        // A changed source permit, consent/context or daemon scope cannot
        // resume CURRENT counters/predictions from the former technical job.
        self.historical.extend(self.terminals.drain(..));
        if self.historical.len() > MAX_TECHNICAL_TERMINALS {
            self.historical
                .drain(..self.historical.len() - MAX_TECHNICAL_TERMINALS);
        }
        self.attempts_this_scope = 0;
        self.last_training_ms = None;
        self.training_ema_ms = None;
        self.training_count = 0;
        // Workload/context or optional-off is NOT a new producer permit. A
        // missing event in the same worker stream survives those boundaries;
        // otherwise a workload flip could launder a lost heldout failure.
    }

    /// Only a new opaque Source5 producer handle (or complete revoke)
    /// establishes a new worker-trust incarnation. Old negatives remain in
    /// the bounded historical log, never resumed as live models/receipts.
    pub fn reset_new_producer(&mut self) {
        self.reset_scope();
        self.last_attempt_sequence = 0;
        self.delivery_tainted = false;
        self.event_delivery_loss_count = 0;
    }

    fn push_terminal(&mut self, report: TechnicalTaskTerminal) {
        if self.terminals.len() >= MAX_TECHNICAL_TERMINALS {
            self.terminals.pop_front();
        }
        self.terminals.push_back(report);
    }

    pub fn evidence(&self) -> TechnicalTaskEvidence {
        let mut result = TechnicalTaskEvidence {
            actual_worker_begins: self.attempts_this_scope as u16,
            pending: u16::from(self.pending.is_some()),
            restored_historical_only: self.historical.len() as u16,
            technical_worker_provenance: self.attempts_this_scope > 0,
            event_delivery_loss_count: self.event_delivery_loss_count,
            complete_event_stream: !self.delivery_tainted,
            ..TechnicalTaskEvidence::default()
        };
        let mut model_error = 0.0;
        let mut baseline_error = 0.0;
        for report in &self.terminals {
            match report.terminal {
                TechnicalTaskTerminalKind::Succeeded => result.real_succeeded += 1,
                TechnicalTaskTerminalKind::Failed => result.real_failed += 1,
                TechnicalTaskTerminalKind::Censored => result.censored += 1,
            }
            if !self.delivery_tainted
                && report.cohort == TechnicalTaskCohort::Heldout
                && report.prequential_scored
            {
                if let (Some(actual), Some(model), Some(baseline)) = (
                    report.worker_elapsed_ms,
                    report.frozen_prediction_ms,
                    report.frozen_persistence_ms,
                ) {
                    result.heldout_prequential_scored += 1;
                    model_error += (model - actual).abs();
                    baseline_error += (baseline - actual).abs();
                }
            }
        }
        if result.heldout_prequential_scored > 0 {
            let n = f64::from(result.heldout_prequential_scored);
            result.heldout_model_mae_ms = Some(model_error / n);
            result.heldout_persistence_mae_ms = Some(baseline_error / n);
        }
        result
    }

    /// Only terminal descriptions, including an explicitly censored open
    /// attempt, enter root-owned checkpoint; no permit/pending/EMA authority.
    pub fn checkpoint_terminals(&self) -> Vec<TechnicalTaskTerminal> {
        let mut all = self
            .historical
            .iter()
            .chain(self.terminals.iter())
            .cloned()
            .collect::<Vec<_>>();
        if let Some(pending) = &self.pending {
            all.push(pending.summary.clone());
        }
        if all.len() > MAX_TECHNICAL_TERMINALS {
            all.drain(..all.len() - MAX_TECHNICAL_TERMINALS);
        }
        all
    }

    pub fn restore_terminal_history(&mut self, history: Vec<TechnicalTaskTerminal>) -> bool {
        if !valid_terminal_history(&history) {
            return false;
        }
        self.reset_scope();
        self.terminals.clear();
        self.historical = history;
        true
    }
}

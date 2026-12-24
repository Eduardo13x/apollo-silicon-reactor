//! Typed privilege boundary for host mutations.
//!
//! The current broker is in-process so existing mediator effectors remain the
//! syscall authority. Keeping the request surface closed and authority checked
//! here allows a future out-of-process root broker without changing planners.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex};

use crate::engine::active_coalition_envelope::CoalitionGuard;
use crate::engine::continuity::{AuthorityPurpose, ContinuityGuardian};
use crate::engine::daemon_helpers::{
    frozen_birth_definitively_stale, frozen_process_identity, AsyncCommandQueue, UnfreezeOutcome,
};
use crate::engine::decision_ledger::ActuatorDecisionOutcome;
use crate::engine::execute_actions::{
    decision_event_for_root_action, execute_actions_authorized, recover_sysctl_with_timeout,
    startup_sysctl_recovery_keys, ExecuteOutcomes,
};
use crate::engine::mach_qos::MachQoSManager;
use crate::engine::types::FrozenEntry;
use crate::engine::types::{CapabilityReport, RootAction};

const MAX_ACTIONS_PER_BATCH: usize = 512;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrokerMode {
    InProcessRoot,
    DryRun,
    Denied,
}

impl BrokerMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::InProcessRoot => "in_process_root",
            Self::DryRun => "dry_run",
            Self::Denied => "denied",
        }
    }
}

pub struct ActuationRequest<'a> {
    pub actions: Vec<RootAction>,
    pub caps: &'a CapabilityReport,
    pub journal_path: &'a Path,
    pub frozen: &'a mut HashSet<u32>,
    pub learned_protected: &'a [String],
    pub learned_interactive: &'a [String],
    pub qos_mgr: Option<&'a Arc<Mutex<MachQoSManager>>>,
    pub async_commands: Option<&'a AsyncCommandQueue>,
    pub memory_pressure: f64,
    pub thrashing_score: f64,
    pub coalition_guard: Option<&'a CoalitionGuard<'a>>,
    pub cpu_pegged_fraction: f64,
    pub continuity: BrokerContinuity<'a>,
}

pub enum BrokerContinuity<'a> {
    Guarded {
        guardian: &'a mut ContinuityGuardian,
        purpose: AuthorityPurpose,
    },
    /// Only valid when the broker itself is dry-run or denied. A live root
    /// broker refuses unguarded mutations.
    Observational,
}

#[derive(Debug)]
pub struct BrokerExecution {
    pub outcomes: ExecuteOutcomes,
    pub requests: u64,
    pub rejected: u64,
    pub mode: BrokerMode,
}

impl BrokerExecution {
    /// Aggregate sequential single-action invocations without losing receipts,
    /// counters or freeze identities.
    pub fn merge(&mut self, mut next: Self) {
        self.requests = self.requests.saturating_add(next.requests);
        self.rejected = self.rejected.saturating_add(next.rejected);
        if next.mode == BrokerMode::Denied {
            self.mode = next.mode;
        }
        let a = &mut self.outcomes;
        let b = &mut next.outcomes;
        a.boosts_applied = a.boosts_applied.saturating_add(b.boosts_applied);
        a.throttles_applied = a.throttles_applied.saturating_add(b.throttles_applied);
        a.freezes_applied = a.freezes_applied.saturating_add(b.freezes_applied);
        a.unfreezes_applied = a.unfreezes_applied.saturating_add(b.unfreezes_applied);
        a.paging_hints_applied = a
            .paging_hints_applied
            .saturating_add(b.paging_hints_applied);
        a.sysctl_applied = a.sysctl_applied.saturating_add(b.sysctl_applied);
        a.failures = a.failures.saturating_add(b.failures);
        a.critical_background_skips = a
            .critical_background_skips
            .saturating_add(b.critical_background_skips);
        a.invalid_sysctl_denied = a
            .invalid_sysctl_denied
            .saturating_add(b.invalid_sysctl_denied);
        a.throttle_reverted = a.throttle_reverted.saturating_add(b.throttle_reverted);
        a.thread_qos_applied = a.thread_qos_applied.saturating_add(b.thread_qos_applied);
        a.thread_qos_hot_routes = a
            .thread_qos_hot_routes
            .saturating_add(b.thread_qos_hot_routes);
        a.thread_qos_cold_routes = a
            .thread_qos_cold_routes
            .saturating_add(b.thread_qos_cold_routes);
        a.journal_rotations = a.journal_rotations.saturating_add(b.journal_rotations);
        a.journal_rotation_failures = a
            .journal_rotation_failures
            .saturating_add(b.journal_rotation_failures);
        a.boosts_noop = a.boosts_noop.saturating_add(b.boosts_noop);
        if b.last_error.is_some() {
            a.last_error = b.last_error.take();
        }
        a.last_skip = b.last_skip.take();
        for skip in b.top_skipped.drain(..) {
            if a.top_skipped.len() < 12 && !a.top_skipped.contains(&skip) {
                a.top_skipped.push(skip);
            }
        }
        a.newly_frozen_pids.append(&mut b.newly_frozen_pids);
        a.newly_unfrozen_pids.append(&mut b.newly_unfrozen_pids);
        a.newly_frozen_identity.append(&mut b.newly_frozen_identity);
        a.audit_traces.append(&mut b.audit_traces);
        a.decision_events.extend_buffer(&b.decision_events);
    }
}

#[derive(Debug, Clone, Copy)]
pub struct ActuationBroker {
    mode: BrokerMode,
}

impl ActuationBroker {
    pub fn from_runtime(caps: &CapabilityReport, dry_run: bool) -> Self {
        let actual_root = {
            #[cfg(unix)]
            {
                unsafe { libc::geteuid() == 0 }
            }
            #[cfg(not(unix))]
            {
                caps.is_root
            }
        };
        let mode = if dry_run {
            BrokerMode::DryRun
        } else if caps.is_root && actual_root {
            BrokerMode::InProcessRoot
        } else {
            BrokerMode::Denied
        };
        Self { mode }
    }

    pub fn mode(self) -> BrokerMode {
        self.mode
    }

    /// Read-only bootstrap inventory. Dry-run and denied clients do not open
    /// the production WAL.
    pub fn pending_sysctl_recovery(
        self,
        caps: &CapabilityReport,
    ) -> std::io::Result<Vec<(String, i64)>> {
        if self.mode != BrokerMode::InProcessRoot || !caps.can_sysctl {
            return Ok(Vec::new());
        }
        startup_sysctl_recovery_keys()
    }

    /// Use the normal disruptive sysctl budget: restart recovery does not
    /// bypass media, wake, protection, or settling guards. The worker alone
    /// can restore an exact durable preimage; this call cannot submit a write.
    pub fn try_recover_sysctl(
        self,
        caps: &CapabilityReport,
        guardian: &mut ContinuityGuardian,
        key: &str,
        original: i64,
    ) -> bool {
        if self.mode != BrokerMode::InProcessRoot || !caps.can_sysctl {
            return false;
        }
        let action = RootAction::set_sysctl(
            key.to_owned(),
            original.to_string(),
            "sysctl WAL restart reconciliation",
            crate::engine::audit_types::DecisionReason::PressureContext,
        );
        guardian
            .authorize_root_action(&action, AuthorityPurpose::Normal)
            .is_ok()
            && recover_sysctl_with_timeout(key, original)
    }

    pub fn execute(self, request: ActuationRequest<'_>) -> BrokerExecution {
        self.execute_with_boost_trial(request, |_| None)
    }

    /// Controlled single-effect entrypoint. The request must carry no other
    /// actions; the owned permit is consumed before any guardian or effector.
    pub fn execute_permitted(
        self,
        permit: super::causal_saga_consumption::EffectPermit,
        action: RootAction,
        request: ActuationRequest<'_>,
    ) -> Result<BrokerExecution, super::causal_saga::SagaError> {
        self.execute_permitted_with_boost_trial(permit, action, request, |_| None)
    }

    pub fn execute_permitted_with_boost_trial(
        self,
        permit: super::causal_saga_consumption::EffectPermit,
        action: RootAction,
        request: ActuationRequest<'_>,
        trial: impl FnMut(&RootAction) -> Option<crate::engine::boost_trial::BoostAssignment>,
    ) -> Result<BrokerExecution, super::causal_saga::SagaError> {
        self.execute_permitted_with_restore(permit, action, request, trial, None)
    }

    /// Live FreezeProcess requires a durable exact restoration capability
    /// provisioned from the same Guardian permit that authorizes SIGSTOP.
    pub(crate) fn execute_permitted_with_restore(
        self,
        permit: super::causal_saga_consumption::EffectPermit,
        action: RootAction,
        mut request: ActuationRequest<'_>,
        trial: impl FnMut(&RootAction) -> Option<crate::engine::boost_trial::BoostAssignment>,
        restore_authority: Option<(&Path, &super::causal_saga::Digest)>,
    ) -> Result<BrokerExecution, super::causal_saga::SagaError> {
        if !request.actions.is_empty() {
            return Err(super::causal_saga::SagaError::InvalidEvidence);
        }
        permit.authorize_action(&action)?;
        request.actions.push(action);
        let mode = self.mode;
        // Only an owned Saga permit may enter the live guarded normal path.
        Ok(
            self.execute_with_guardian_commit(request, trial, |action, permit, purpose| {
                if mode != BrokerMode::InProcessRoot {
                    return true;
                }
                let RootAction::FreezeProcess {
                    pid,
                    name,
                    reason,
                    decision_reason,
                    start_sec,
                    start_usec,
                } = action
                else {
                    return true;
                };
                let Some((directory, key)) = restore_authority else {
                    return false;
                };
                let restore = RootAction::UnfreezeProcess {
                    pid: *pid,
                    name: name.clone(),
                    reason: format!("preauthorized-restore:{reason}"),
                    decision_reason: decision_reason.clone(),
                    start_sec: *start_sec,
                    start_usec: *start_usec,
                };
                let evidence = permit.durable_evidence_authenticated(action, purpose, key);
                super::durable_restore::provision(directory, action, &restore, evidence, key)
                    .is_ok()
            }),
        )
    }

    /// Can only omit/tag one existing boost after Continuity. Cannot replace
    /// an action, acquire authority, or run during dry-run.
    pub fn execute_with_boost_trial(
        self,
        request: ActuationRequest<'_>,
        trial: impl FnMut(&RootAction) -> Option<crate::engine::boost_trial::BoostAssignment>,
    ) -> BrokerExecution {
        // This public API cannot demonstrate a durable action permit. The
        // compatibility surface is restricted to Guardian-approved sysctl
        // restoration. All normal privileged effects must arrive through
        // execute_permitted or execute_mechanical_durable.
        if self.mode == BrokerMode::InProcessRoot {
            let restore_sysctl_only = matches!(
                &request.continuity,
                BrokerContinuity::Guarded {
                    purpose: AuthorityPurpose::Restore,
                    ..
                }
            ) && !request.actions.is_empty()
                && request
                    .actions
                    .iter()
                    .all(|a| matches!(a, RootAction::SetSysctl(_)));
            if !restore_sysctl_only {
                return self.execute_restore_only(request);
            }
        }
        self.execute_with_guardian_commit(request, trial, |_, _, _| true)
    }

    pub fn execute_mechanical_durable<S: super::causal_saga_learning::TrustedAnchorProvisioning>(
        self,
        mut request: ActuationRequest<'_>,
        directory: &Path,
        store: &S,
        key: &super::causal_saga::Digest,
    ) -> BrokerExecution {
        if self.mode != BrokerMode::InProcessRoot || request.actions.len() != 1 {
            return self.execute_restore_only(request);
        }
        let queue = request.async_commands.take();
        let original = request.actions[0].clone();
        let mut executed_anchor = None;
        let mut synchronous_anchor = None;
        let mut commit = |action: &RootAction,
                          permit: &super::continuity::ContinuityPermit,
                          purpose: AuthorityPurpose| {
            let permit_issued_at_ms = permit.issued_at_ms();
            let commit_started = std::time::Instant::now();
            use super::{
                causal_saga::SagaStage,
                causal_saga_consumption::consume,
                causal_saga_learning::{advance_verified_commitment, provision},
                proof_chain::sha256,
            };
            if super::cognitive_contract::mechanical_exception(action).is_none() {
                return false;
            }
            let evidence = permit.durable_evidence_authenticated(action, purpose, key);
            let restore_evidence = match action {
                RootAction::FreezeProcess {
                    pid,
                    name,
                    reason,
                    decision_reason,
                    start_sec,
                    start_usec,
                } => {
                    let restore = RootAction::UnfreezeProcess {
                        pid: *pid,
                        name: name.clone(),
                        reason: format!("preauthorized-restore:{reason}"),
                        decision_reason: decision_reason.clone(),
                        start_sec: *start_sec,
                        start_usec: *start_usec,
                    };
                    if super::durable_restore::provision(
                        directory,
                        action,
                        &restore,
                        evidence.clone(),
                        key,
                    )
                    .is_err()
                    {
                        return false;
                    }
                    true
                }
                RootAction::UnfreezeProcess { .. } => true,
                _ => false,
            };
            if !restore_evidence {
                return false;
            }
            let digest = sha256(&evidence);
            let action_digest = sha256(&action.canonical_bytes());
            let mut identity_bytes = b"apollo/mechanical-saga/v1\0".to_vec();
            identity_bytes.extend_from_slice(&digest);
            let identity = sha256(&identity_bytes);
            let result = (|| {
                use std::io::Write;
                let name: String = digest.iter().map(|b| format!("{b:02x}")).collect();
                let path = directory.join(format!("{name}.guardian"));
                let mut temp = tempfile::NamedTempFile::new_in(directory).map_err(|e| {
                    super::causal_saga_consumption::ConsumeError::Journal(
                        super::causal_saga_journal::JournalError::Io(e),
                    )
                })?;
                temp.write_all(&evidence)
                    .and_then(|_| temp.as_file().sync_all())
                    .map_err(|e| {
                        super::causal_saga_consumption::ConsumeError::Journal(
                            super::causal_saga_journal::JournalError::Io(e),
                        )
                    })?;
                temp.persist_noclobber(path).map_err(|e| {
                    super::causal_saga_consumption::ConsumeError::Journal(
                        super::causal_saga_journal::JournalError::Io(e.error),
                    )
                })?;
                std::fs::File::open(directory)
                    .and_then(|f| f.sync_all())
                    .map_err(|e| {
                        super::causal_saga_consumption::ConsumeError::Journal(
                            super::causal_saga_journal::JournalError::Io(e),
                        )
                    })?;
                let mut anchor =
                    provision(directory, store, identity, digest, digest, digest, key)?;
                for stage in [
                    SagaStage::Proposed,
                    SagaStage::Decided,
                    SagaStage::Materialized,
                ] {
                    anchor = advance_verified_commitment(
                        directory,
                        store,
                        &anchor,
                        stage,
                        action_digest,
                        digest,
                        key,
                    )?;
                }
                let owned = consume(directory, store, &anchor, action_digest, digest, key)?;
                Ok::<_, super::causal_saga_consumption::ConsumeError<S::Error>>(owned)
            })();
            match result {
                Ok(owned) => {
                    if matches!(action, RootAction::ToggleSpotlight { .. }) {
                        executed_anchor = Some(owned);
                    } else {
                        let anchor = *owned.anchor();
                        if owned.authorize_action(action).is_err() {
                            return false;
                        }
                        synchronous_anchor = Some(anchor);
                    }
                    true
                }
                Err(super::causal_saga_consumption::ConsumeError::Store(_)) => {
                    if let RootAction::UnfreezeProcess { .. } = action {
                        // External CAS outage may use only the pre-freeze,
                        // authenticated, identity-bound, single-use capability.
                        super::durable_restore::claim(
                            directory,
                            action,
                            &evidence,
                            permit_issued_at_ms.saturating_add(
                                commit_started
                                    .elapsed()
                                    .as_millis()
                                    .min(u128::from(u64::MAX))
                                    as u64,
                            ),
                            key,
                        )
                        .is_ok()
                    } else {
                        false
                    }
                }
                Err(_) => false,
            }
        };
        if matches!(&original, RootAction::ToggleSpotlight { .. }) {
            let mut outcomes = ExecuteOutcomes::default();
            let approved = request.caps.can_mdutil
                && queue.is_some()
                && match &mut request.continuity {
                    BrokerContinuity::Guarded { guardian, purpose } => guardian
                        .authorize_root_action(&original, *purpose)
                        .is_ok_and(|permit| commit(&original, &permit, *purpose)),
                    _ => false,
                };
            drop(commit);
            if approved {
                if let (Some(queue), Some(owned)) = (queue, executed_anchor) {
                    if let Ok(submission) = queue.submit_spotlight(
                        original.clone(),
                        owned,
                        directory.to_path_buf(),
                        *key,
                    ) {
                        let mut event = submission.pending_event(0);
                        if let Ok(intent) =
                            super::cognitive_contract::UnifiedIntent::from_root_action(&original)
                        {
                            event = event.with_unified_intent(intent);
                        }
                        outcomes.decision_events.push(event);
                        return BrokerExecution {
                            outcomes,
                            requests: 1,
                            rejected: 0,
                            mode: self.mode,
                        };
                    }
                }
            }
            outcomes
                .decision_events
                .push(decision_event_for_root_action(
                    &original,
                    ActuatorDecisionOutcome::Blocked,
                    "Spotlight durable submission rejected".into(),
                ));
            return BrokerExecution {
                outcomes,
                requests: 1,
                rejected: 1,
                mode: self.mode,
            };
        }
        let execution = self.execute_with_guardian_commit(
            request,
            |_| None,
            |action, permit, purpose| {
                if !commit(action, permit, purpose) {
                    return false;
                }
                true
            },
        );
        drop(commit);
        if let Some(anchor) = synchronous_anchor {
            match super::causal_saga_receipt::verify_evidence(&anchor, &original, &execution) {
                Ok(receipt) => {
                    if super::causal_saga_receipt::persist_receipt(directory, &receipt, key)
                        .is_err()
                    {
                        tracing::error!("mechanical effect executed but receipt persistence failed; do not retry");
                    }
                }
                Err(_) => tracing::warn!("mechanical execution has no verified applied receipt"),
            }
        }
        execution
    }

    pub fn execute_restore_only(self, request: ActuationRequest<'_>) -> BrokerExecution {
        self.execute_with_guardian_commit(request, |_| None, |_, _, _| false)
    }

    /// Restore frozen processes only through the durable mechanical saga.
    /// Direct SIGCONT is refused; missing authority or capability is an incident.
    pub fn unfreeze_frozen_entries<S: super::causal_saga_learning::TrustedAnchorProvisioning>(
        self,
        entries: &HashMap<u32, FrozenEntry>,
        caps: &CapabilityReport,
        journal_path: &Path,
        dry_run: bool,
        guardian: &mut ContinuityGuardian,
        saga_authority: Option<(&S, &super::causal_saga::Digest)>,
        learned_protected: &[String],
        learned_interactive: &[String],
    ) -> UnfreezeOutcome {
        let mut outcome = UnfreezeOutcome::default();
        let directory = std::env::var_os("APOLLO_SAGA_JOURNAL_DIR")
            .map(std::path::PathBuf::from)
            .filter(|path| path.is_absolute());
        for (&pid, entry) in entries {
            if crate::engine::proc_taskinfo::is_zombie_pid(pid) {
                outcome.stale_pids.push(pid);
                continue;
            }
            if frozen_process_identity(pid, entry).is_none() {
                if frozen_birth_definitively_stale(pid, entry.start_sec, entry.start_usec) {
                    outcome.stale_pids.push(pid);
                } else {
                    outcome.failed_pids.push(pid);
                }
                continue;
            }
            let Some(start_usec) = entry.start_usec else {
                outcome.failed_pids.push(pid);
                continue;
            };
            let Some((store, key)) = saga_authority else {
                outcome.failed_pids.push(pid);
                continue;
            };
            let Some(directory) = directory.as_ref() else {
                outcome.failed_pids.push(pid);
                continue;
            };
            let Ok(action) = super::durable_restore::load_restore_action(
                directory,
                pid,
                entry.start_sec,
                start_usec,
                key,
            ) else {
                outcome.failed_pids.push(pid);
                continue;
            };
            let mut frozen: HashSet<u32> = entries.keys().copied().collect();
            let request = ActuationRequest {
                actions: vec![action],
                caps,
                journal_path,
                frozen: &mut frozen,
                learned_protected,
                learned_interactive,
                qos_mgr: None,
                async_commands: None,
                memory_pressure: 0.0,
                thrashing_score: 0.0,
                coalition_guard: None,
                cpu_pegged_fraction: 0.0,
                continuity: BrokerContinuity::Guarded {
                    guardian,
                    purpose: AuthorityPurpose::Restore,
                },
            };
            let execution = if dry_run || self.mode != BrokerMode::InProcessRoot {
                self.execute_restore_only(request)
            } else {
                self.execute_mechanical_durable(request, directory, store, key)
            };
            if execution.outcomes.newly_unfrozen_pids.contains(&pid)
                || execution.outcomes.unfreezes_applied > 0
            {
                outcome.applied_pids.push(pid);
                if let Some(prio) = entry.original_jetsam_priority {
                    if frozen_process_identity(pid, entry).is_some() {
                        let result = crate::engine::jetsam_control::set_priority(pid, prio);
                        if let Err(error) = result {
                            if crate::engine::effect_ledger::memorystatus_permission_refusal(&error)
                            {
                                outcome.jetsam_blocked.push((pid, error));
                            } else {
                                outcome.jetsam_failed.push((pid, error));
                            }
                        }
                    } else {
                        outcome
                            .jetsam_blocked
                            .push((pid, "jetsam restore skipped: identity changed".to_string()));
                    }
                }
                continue;
            }
            let detail = execution
                .outcomes
                .decision_events
                .as_slice()
                .first()
                .map(|event| event.detail.as_str())
                .unwrap_or("");
            if detail.contains("stale")
                || detail.contains("identity")
                || detail.contains("recycl")
                || frozen_birth_definitively_stale(pid, entry.start_sec, entry.start_usec)
            {
                outcome.stale_pids.push(pid);
            } else {
                outcome.failed_pids.push(pid);
            }
        }
        outcome
    }

    fn execute_with_guardian_commit(
        self,
        mut request: ActuationRequest<'_>,
        mut trial: impl FnMut(&RootAction) -> Option<crate::engine::boost_trial::BoostAssignment>,
        mut commit: impl FnMut(
            &RootAction,
            &super::continuity::ContinuityPermit,
            AuthorityPurpose,
        ) -> bool,
    ) -> BrokerExecution {
        let requests = request.actions.len() as u64;
        let trial_eligible = self.mode == BrokerMode::InProcessRoot
            && requests == 1
            && matches!(
                &request.continuity,
                BrokerContinuity::Guarded {
                    purpose: AuthorityPurpose::Normal,
                    ..
                }
            );
        if self.mode == BrokerMode::Denied || request.actions.len() > MAX_ACTIONS_PER_BATCH {
            let reason = if self.mode == BrokerMode::Denied {
                "actuation broker denied: root authority mismatch"
            } else {
                "actuation broker denied: batch exceeds 512 actions"
            };
            let mut outcomes = ExecuteOutcomes {
                failures: requests,
                last_error: Some(reason.to_string()),
                ..ExecuteOutcomes::default()
            };
            for action in &request.actions {
                outcomes
                    .decision_events
                    .push(decision_event_for_root_action(
                        action,
                        ActuatorDecisionOutcome::Rejected,
                        reason.to_string(),
                    ));
            }
            return BrokerExecution {
                outcomes,
                requests,
                rejected: requests,
                mode: BrokerMode::Denied,
            };
        }

        let mut continuity_events = Vec::new();
        let mut continuity_rejected = 0u64;
        match &mut request.continuity {
            BrokerContinuity::Guarded { guardian, purpose } => {
                let mut admitted = Vec::with_capacity(request.actions.len());
                for action in request.actions.drain(..) {
                    match guardian.authorize_root_action(&action, *purpose) {
                        Ok(permit) if commit(&action, &permit, *purpose) => admitted.push(action),
                        Ok(_) => {
                            continuity_rejected = continuity_rejected.saturating_add(1);
                            continuity_events.push(decision_event_for_root_action(
                                &action,
                                ActuatorDecisionOutcome::Blocked,
                                "durable-guardian-authorization-missing".into(),
                            ));
                        }
                        Err(blocker) => {
                            continuity_rejected = continuity_rejected.saturating_add(1);
                            continuity_events.push(decision_event_for_root_action(
                                &action,
                                ActuatorDecisionOutcome::Blocked,
                                format!("continuity-guardian:{}", blocker.as_str()),
                            ));
                        }
                    }
                }
                request.actions = admitted;
            }
            BrokerContinuity::Observational if self.mode == BrokerMode::InProcessRoot => {
                let reason = "actuation broker denied: continuity authority missing";
                let mut outcomes = ExecuteOutcomes {
                    failures: requests,
                    last_error: Some(reason.to_string()),
                    ..ExecuteOutcomes::default()
                };
                for action in &request.actions {
                    outcomes
                        .decision_events
                        .push(decision_event_for_root_action(
                            action,
                            ActuatorDecisionOutcome::Rejected,
                            reason.to_string(),
                        ));
                }
                return BrokerExecution {
                    outcomes,
                    requests,
                    rejected: requests,
                    mode: BrokerMode::Denied,
                };
            }
            BrokerContinuity::Observational => {}
        }

        let mut assigned = None;
        if trial_eligible
            && request.actions.len() == 1
            && matches!(request.actions[0], RootAction::BoostProcess { .. })
        {
            let action = &request.actions[0];
            if let Some(assignment) = trial(action).filter(|assignment| assignment.correlation > 0)
            {
                let event = decision_event_for_root_action(
                    action,
                    ActuatorDecisionOutcome::Blocked,
                    "boost trial: optional acceleration withheld".into(),
                )
                .with_correlation(assignment.correlation);
                if assignment.withhold {
                    continuity_events.push(event);
                    request.actions.clear();
                } else {
                    assigned = Some((
                        event.proposal.action_key,
                        event.proposal.target,
                        assignment.correlation,
                    ));
                }
            }
        }
        let mut outcomes = execute_actions_authorized(
            request.actions,
            request.caps,
            request.journal_path,
            request.frozen,
            request.learned_protected,
            request.learned_interactive,
            request.qos_mgr,
            request.async_commands,
            self.mode == BrokerMode::DryRun,
            request.memory_pressure,
            request.thrashing_score,
            request.coalition_guard,
            request.cpu_pegged_fraction,
        );
        if let Some((key, target, correlation)) = assigned {
            for event in outcomes.decision_events.events_mut() {
                if event.proposal.action_key == key && event.proposal.target == target {
                    event.correlation_id = Some(correlation);
                }
            }
        }
        outcomes.decision_events.extend(continuity_events);
        BrokerExecution {
            outcomes,
            requests,
            rejected: continuity_rejected,
            mode: self.mode,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::audit_types::DecisionReason;
    use crate::engine::decision_ledger::ActuatorDecisionOutcome;

    fn caps(is_root: bool) -> CapabilityReport {
        CapabilityReport {
            can_taskpolicy: false,
            can_sysctl: false,
            can_memorystatus: false,
            can_memory_pressure_send: false,
            can_mdutil: false,
            can_tmutil: false,
            is_root,
            p_core_count: None,
            e_core_count: None,
            unavailable: Vec::new(),
            memorystatus_probe: None,
            task_for_pid_probe: None,
        }
    }

    #[test]
    fn controlled_broker_rejects_mismatched_action_before_effect() {
        use crate::engine::causal_saga_consumption::EffectPermit;
        let action = |enabled| RootAction::ToggleSpotlight {
            enabled,
            reason: "test".into(),
            decision_reason: DecisionReason::PressureContext,
        };
        let permit = EffectPermit::test_for_action(&action(true));
        let mut frozen = HashSet::new();
        let capabilities = caps(false);
        let dir = tempfile::tempdir().unwrap();
        let journal = dir.path().join("effects");
        let result = ActuationBroker {
            mode: BrokerMode::InProcessRoot,
        }
        .execute_permitted(
            permit,
            action(false),
            ActuationRequest {
                actions: vec![],
                caps: &capabilities,
                journal_path: &journal,
                frozen: &mut frozen,
                learned_protected: &[],
                learned_interactive: &[],
                qos_mgr: None,
                async_commands: None,
                memory_pressure: 0.0,
                thrashing_score: 0.0,
                coalition_guard: None,
                cpu_pegged_fraction: 0.0,
                continuity: BrokerContinuity::Observational,
            },
        );
        assert!(matches!(
            result,
            Err(crate::engine::causal_saga::SagaError::InvalidEvidence)
        ));
        assert!(!journal.exists());
        assert!(frozen.is_empty());
    }

    #[test]
    fn non_root_mutation_authority_fails_closed() {
        assert_eq!(
            ActuationBroker::from_runtime(&caps(false), false).mode(),
            BrokerMode::Denied
        );
    }

    #[test]
    fn dry_run_authority_is_available_without_root() {
        assert_eq!(
            ActuationBroker::from_runtime(&caps(false), true).mode(),
            BrokerMode::DryRun
        );
    }

    #[test]
    fn denied_batch_returns_one_rejected_event_per_root_action() {
        let mut frozen = HashSet::new();
        let capabilities = caps(false);
        let journal = std::env::temp_dir().join("apollo-broker-rejected-events.jsonl");
        let actions = vec![RootAction::BoostProcess {
            pid: 42,
            name: "Example".to_string(),
            reason: "test".to_string(),
            decision_reason: DecisionReason::InteractiveFocus,
            start_sec: 1,
            start_usec: 0,
        }];

        let execution = ActuationBroker {
            mode: BrokerMode::Denied,
        }
        .execute_with_boost_trial(
            ActuationRequest {
                actions,
                caps: &capabilities,
                journal_path: &journal,
                frozen: &mut frozen,
                learned_protected: &[],
                learned_interactive: &[],
                qos_mgr: None,
                async_commands: None,
                memory_pressure: 0.5,
                thrashing_score: 0.0,
                coalition_guard: None,
                cpu_pegged_fraction: 0.0,
                continuity: BrokerContinuity::Observational,
            },
            |_| panic!("denied authority must never offer an experiment"),
        );

        assert_eq!(execution.outcomes.decision_events.len(), 1);
        assert_eq!(
            execution.outcomes.decision_events.as_slice()[0].outcome,
            ActuatorDecisionOutcome::Rejected
        );
    }

    #[test]
    fn dry_run_cannot_randomize_or_withhold_an_action() {
        let mut frozen = HashSet::new();
        let capabilities = caps(false);
        let journal = std::env::temp_dir().join("apollo-broker-trial-dry-run.jsonl");
        ActuationBroker {
            mode: BrokerMode::DryRun,
        }
        .execute_with_boost_trial(
            ActuationRequest {
                actions: vec![RootAction::BoostProcess {
                    pid: 42,
                    name: "Example".into(),
                    reason: "test".into(),
                    decision_reason: DecisionReason::InteractiveFocus,
                    start_sec: 1,
                    start_usec: 0,
                }],
                caps: &capabilities,
                journal_path: &journal,
                frozen: &mut frozen,
                learned_protected: &[],
                learned_interactive: &[],
                qos_mgr: None,
                async_commands: None,
                memory_pressure: 0.2,
                thrashing_score: 0.0,
                coalition_guard: None,
                cpu_pegged_fraction: 0.0,
                continuity: BrokerContinuity::Observational,
            },
            |_| panic!("dry-run cannot offer an experiment"),
        );
        let _ = std::fs::remove_file(journal);
    }

    #[test]
    fn omission_is_receipted_after_continuity_and_never_runs_the_actuator() {
        use crate::engine::boost_trial::BoostAssignment;
        use crate::engine::continuity::ContinuityIdentity;
        let mut frozen = HashSet::new();
        let capabilities = caps(true);
        let journal = std::env::temp_dir().join("apollo-broker-omitted-boost.jsonl");
        let mut guardian = ContinuityGuardian::new(ContinuityIdentity::default());
        let action = RootAction::BoostProcess {
            pid: 42,
            name: "Example".into(),
            reason: "test".into(),
            decision_reason: DecisionReason::InteractiveFocus,
            start_sec: 1,
            start_usec: 0,
        };
        let broker = ActuationBroker {
            mode: BrokerMode::InProcessRoot,
        };
        for attempt in 0..2 {
            let request = ActuationRequest {
                actions: vec![action.clone()],
                caps: &capabilities,
                journal_path: &journal,
                frozen: &mut frozen,
                learned_protected: &[],
                learned_interactive: &[],
                qos_mgr: None,
                async_commands: None,
                memory_pressure: 0.2,
                thrashing_score: 0.0,
                coalition_guard: None,
                cpu_pegged_fraction: 0.0,
                continuity: BrokerContinuity::Guarded {
                    guardian: &mut guardian,
                    purpose: AuthorityPurpose::Normal,
                },
            };
            // Exercise the private, already-authorized continuity path.
            // The public broker route must never grant this authorization.
            let execution = broker.execute_with_guardian_commit(
                request,
                |_| {
                    assert_eq!(attempt, 0, "Continuity rejection must precede the offer");
                    Some(BoostAssignment {
                        correlation: 77,
                        withhold: true,
                    })
                },
                |_, _, _| true,
            );
            assert_eq!(execution.outcomes.boosts_applied, 0);
            if attempt == 0 {
                let event = &execution.outcomes.decision_events.as_slice()[0];
                assert_eq!(event.outcome, ActuatorDecisionOutcome::Blocked);
                assert_eq!(event.correlation_id, Some(77));
            } else {
                assert_eq!(execution.rejected, 1);
            }
        }
    }

    #[test]
    fn public_root_broker_cannot_bypass_saga_with_a_guardian() {
        use crate::engine::continuity::ContinuityIdentity;
        let mut frozen = HashSet::new();
        let capabilities = caps(true);
        let directory = tempfile::tempdir().unwrap();
        let journal = directory.path().join("no-root-bypass.jsonl");
        let mut guardian = ContinuityGuardian::new(ContinuityIdentity::default());
        let execution = ActuationBroker {
            mode: BrokerMode::InProcessRoot,
        }
        .execute(ActuationRequest {
            actions: vec![RootAction::ToggleSpotlight {
                enabled: false,
                reason: "no direct effect".into(),
                decision_reason: DecisionReason::PressureContext,
            }],
            caps: &capabilities,
            journal_path: &journal,
            frozen: &mut frozen,
            learned_protected: &[],
            learned_interactive: &[],
            qos_mgr: None,
            async_commands: None,
            memory_pressure: 0.1,
            thrashing_score: 0.0,
            coalition_guard: None,
            cpu_pegged_fraction: 0.0,
            continuity: BrokerContinuity::Guarded {
                guardian: &mut guardian,
                purpose: AuthorityPurpose::Normal,
            },
        });
        assert_eq!(execution.outcomes.decision_events.len(), 1);
        assert_ne!(
            execution.outcomes.decision_events.as_slice()[0].outcome,
            ActuatorDecisionOutcome::Applied
        );
        assert!(frozen.is_empty());
        assert!(!journal.exists());
    }
}

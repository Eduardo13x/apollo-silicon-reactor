//! Typed privilege boundary for host mutations.
//!
//! The current broker is in-process so existing mediator effectors remain the
//! syscall authority. Keeping the request surface closed and authority checked
//! here allows a future out-of-process root broker without changing planners.

use std::collections::HashSet;
use std::path::Path;
use std::sync::{Arc, Mutex};

use crate::engine::active_coalition_envelope::CoalitionGuard;
use crate::engine::continuity::{AuthorityPurpose, ContinuityGuardian};
use crate::engine::daemon_helpers::AsyncCommandQueue;
use crate::engine::decision_ledger::ActuatorDecisionOutcome;
use crate::engine::execute_actions::{
    decision_event_for_root_action, execute_actions, recover_sysctl_with_timeout,
    startup_sysctl_recovery_keys, ExecuteOutcomes,
};
use crate::engine::mach_qos::MachQoSManager;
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

    /// Can only omit/tag one existing boost after Continuity. Cannot replace
    /// an action, acquire authority, or run during dry-run.
    pub fn execute_with_boost_trial(
        self,
        mut request: ActuationRequest<'_>,
        mut trial: impl FnMut(&RootAction) -> Option<crate::engine::boost_trial::BoostAssignment>,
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
                        Ok(_) => admitted.push(action),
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
        let mut outcomes = execute_actions(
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
            let execution = broker.execute_with_boost_trial(request, |_| {
                assert_eq!(attempt, 0, "Continuity rejection must precede the offer");
                Some(BoostAssignment {
                    correlation: 77,
                    withhold: true,
                })
            });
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
}

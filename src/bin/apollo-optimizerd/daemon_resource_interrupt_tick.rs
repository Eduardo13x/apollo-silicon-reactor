//! Main-loop executor for bounded resource-interrupt proposals.
//!
//! The resource sentinel is an observer only. This module is the sole bridge
//! from its typed proposals to Apollo's existing broker and mediator effectors.

use std::collections::HashSet;
use std::path::Path;
use std::sync::atomic::Ordering;

use apollo_engine::engine::actuation_broker::{
    ActuationBroker, ActuationRequest, BrokerContinuity, BrokerMode,
};
use apollo_engine::engine::audit_types::DecisionReason;
use apollo_engine::engine::continuity::{
    ActionRisk, AuthorityPurpose, ContinuityGuardian, DirectActionTarget,
};
use apollo_engine::engine::daemon_helpers::write_frozen_state;
use apollo_engine::engine::daemon_state::SharedState;
use apollo_engine::engine::decision_ledger::{
    ActuatorDecisionEvent, ActuatorDecisionOutcome, CycleDecisionEvents,
};
use apollo_engine::engine::effect_ledger::{
    forget_global_if_justification_and_birth, global_owner_birth_for_justification,
    has_global_recorded_effect_slot, is_global_owner, is_global_owner_for_birth, is_global_tracked,
    record_global, AppliedEffect, DEFAULT_TTL,
};
use apollo_engine::engine::io_tiering::{apply_io_tier, IOTier};
use apollo_engine::engine::lock_ext::LockRecover;
use apollo_engine::engine::mach_qos::{MachQoSManager, QoSAuditDisposition, SchedulingTier};
use apollo_engine::engine::mediator::{
    mediate, BlockReason, Effect, MachPolicyEffector, MachPolicyKind, PreCondition, SignalEffector,
};
use apollo_engine::engine::process_identity::ProcessIdentity;
use apollo_engine::engine::safety::is_protected_name;
use apollo_engine::engine::thermal_interrupt::{
    ResourceInterruptActuationWindow, ResourceInterruptProposal, ResourceInterruptProposalBatch,
    ResourceInterruptUnfreezeReason,
};
use apollo_engine::engine::types::{CapabilityReport, FreezeSource, FrozenEntry, RootAction};
use chrono::Utc;

const MIGRATION_OWNER: &str = "thermal: E-core migration";

fn native_migration_has_durable_prewrite(_capability: bool) -> bool {
    // Neither XNU Mach category nor PRIO_DARWIN_BG has a captured, recoverable
    // exact preimage here. Preserve existing undo/recovery, deny NEW writes.
    const THERMAL_NATIVE_XNU_WAL_READY: bool = false;
    THERMAL_NATIVE_XNU_WAL_READY
}

fn migrated_effect_slot_admissible(occupied: bool) -> bool {
    // ResourceInterrupt's PID marker is intentionally ephemeral. The global
    // EffectLedger, not this marker, owns the durable `(PID, effect-kind)`
    // rollback across restart. Never replace an outstanding physical undo.
    !occupied
}

/// A failed identity probe cannot prove the original PID birth exited.
/// Only an independently observed DIFFERENT birth can retire the old
/// scheduling-owner metadata as process-replaced. Same-birth restores still
/// require native Normal readback and cannot use this shortcut.
fn confirmed_migration_birth_replaced(
    observed_birth: Option<(u64, u64)>,
    expected: (u64, u64),
) -> bool {
    expected.0 > 0
        && expected.1 < 1_000_000
        && observed_birth.is_some_and(|current| current.0 > 0 && current != expected)
}

/// A successful Mach syscall or in-memory QoS tier is not a native ACK.
/// Keep the possible mutation's exact undo even when causal credit is denied.
fn migration_apply_receipt(
    did_mutate: bool,
    native_background_readback: Option<bool>,
) -> (ActuatorDecisionOutcome, bool) {
    match (did_mutate, native_background_readback) {
        (true, Some(true)) => (ActuatorDecisionOutcome::Applied, true),
        (true, Some(false)) => (ActuatorDecisionOutcome::Failed, true),
        (true, None) => (ActuatorDecisionOutcome::Blocked, true),
        (false, Some(true)) => (ActuatorDecisionOutcome::NoOp, false),
        (false, Some(false)) => (ActuatorDecisionOutcome::Failed, false),
        (false, None) => (ActuatorDecisionOutcome::Blocked, false),
    }
}

/// A physical restore must be independently confirmed in XNU on the same
/// PID+birth before either Reverted or a terminal NoOp can retire durable undo.
fn migration_restore_receipt(
    did_mutate: bool,
    native_normal_readback: Option<bool>,
) -> (ActuatorDecisionOutcome, bool) {
    match (did_mutate, native_normal_readback) {
        (true, Some(true)) => (ActuatorDecisionOutcome::Reverted, true),
        (false, Some(true)) => (ActuatorDecisionOutcome::NoOp, true),
        (_, Some(false)) => (ActuatorDecisionOutcome::Failed, false),
        (_, None) => (ActuatorDecisionOutcome::Blocked, false),
    }
}

// A late restoration can refer to an earlier birth of the same numerical PID.
// Its terminal must not clear a newer owner's rollback or PID marker.
fn migration_marker_release_allowed(
    submitted_birth: (u64, u64),
    mach_owner_birth: Option<(u64, u64)>,
    darwin_owner_birth: Option<(u64, u64)>,
) -> bool {
    submitted_birth.0 > 0
        && submitted_birth.1 < 1_000_000
        && [mach_owner_birth, darwin_owner_birth]
            .into_iter()
            .flatten()
            .all(|birth| birth == submitted_birth)
}

// Thermal migration and durable restore have independent authority. A new
// memory-pressure freeze, however, cannot borrow a swap-only publication.
fn native_vm_freeze_gate(pressure: f64, is_freeze: bool) -> bool {
    !is_freeze || (pressure.is_finite() && (0.0..=1.0).contains(&pressure))
}

pub(super) fn owns_focus_migration(state: &SharedState, pid: u32, birth: (u64, u64)) -> bool {
    let tracked = state
        .resource_interrupt
        .interrupt_migrated_pids
        .lock_recover()
        .contains(&pid);
    tracked && is_global_owner_for_birth(&AppliedEffect::MachTier { pid }, MIGRATION_OWNER, birth)
}

pub struct ResourceInterruptExecutor<'a> {
    pub state: &'a SharedState,
    pub caps: &'a CapabilityReport,
    pub journal_path: &'a Path,
    pub frozen_state_path: &'a Path,
    pub dry_run: bool,
    pub cycle: u64,
    pub memory_pressure: f64,
    pub continuity_guardian: &'a mut ContinuityGuardian,
}

impl ResourceInterruptExecutor<'_> {
    pub(super) fn restore_native_focus(
        &mut self,
        window: &ResourceInterruptActuationWindow,
    ) -> CycleDecisionEvents {
        use apollo_engine::engine::daemon_helpers::shared_host_monotonic_ns;
        let Some(event) = super::native_focus::take() else {
            return CycleDecisionEvents::default();
        };
        let pid = event.pid;
        let birth = (event.start_sec, event.start_usec);
        if !owns_focus_migration(self.state, pid, birth) {
            super::native_focus::record(|m| &mut m.no_change);
            return CycleDecisionEvents::default();
        }
        let Some(identity) = ProcessIdentity::from_pid(pid)
            .filter(|identity| identity.matches_exact(None, event.start_sec, event.start_usec))
        else {
            super::native_focus::record(|m| &mut m.cancelled);
            return CycleDecisionEvents::default();
        };
        if !super::native_focus::still_current(event) {
            super::native_focus::record(|m| &mut m.cancelled);
            return CycleDecisionEvents::default();
        }
        if !shared_host_monotonic_ns().is_some_and(|now| event.is_fresh(now)) {
            super::native_focus::record(|m| &mut m.stale);
            return CycleDecisionEvents::default();
        }
        super::native_focus::record(|m| &mut m.attempted);
        let events = self.execute_batch(
            window,
            ResourceInterruptProposalBatch::single(ResourceInterruptProposal::RestoreScheduling {
                pid,
                name: identity.name,
                start_sec: event.start_sec,
                start_usec: event.start_usec,
            }),
        );
        let outcome = events.as_slice().first().map(|receipt| receipt.outcome);
        super::native_focus::record(|m| match outcome {
            Some(ActuatorDecisionOutcome::Reverted) => &mut m.restored,
            Some(
                ActuatorDecisionOutcome::Blocked
                | ActuatorDecisionOutcome::Rejected
                | ActuatorDecisionOutcome::Vetoed,
            ) => &mut m.blocked,
            Some(ActuatorDecisionOutcome::Failed) => &mut m.failed,
            Some(ActuatorDecisionOutcome::Expired) => &mut m.stale,
            _ => &mut m.no_change,
        });
        if outcome == Some(ActuatorDecisionOutcome::Reverted) {
            let mut metrics = self.state.metrics.lock_recover();
            metrics.metrics.native_focus_restored =
                metrics.metrics.native_focus_restored.saturating_add(1);
            metrics.metrics.native_focus_last_restore_us = shared_host_monotonic_ns()
                .and_then(|now| now.checked_sub(event.event_ns))
                .map(|ns| ns / 1_000);
        }
        events
    }

    pub fn execute_batch(
        &mut self,
        window: &ResourceInterruptActuationWindow,
        batch: ResourceInterruptProposalBatch,
    ) -> CycleDecisionEvents {
        window.resolve(batch, self.cycle, |proposal| self.execute_one(proposal))
    }

    fn execute_one(&mut self, proposal: ResourceInterruptProposal) -> CycleDecisionEvents {
        // A swap-only generation cannot authorize a NEW pressure-associated
        // SIGSTOP. Keep independent thermal migrations and durable recovery
        // routes available: an unknown VM is never permission to strand undo.
        if !native_vm_freeze_gate(
            self.memory_pressure,
            matches!(&proposal, ResourceInterruptProposal::Freeze { .. }),
        ) {
            return self.single(
                proposal.action_key(),
                proposal.pid(),
                ActuatorDecisionOutcome::Blocked,
                "physical VM acquisition unavailable; new freeze withheld",
            );
        }
        if let Some(events) = self.authority_denial(&proposal) {
            return events;
        }
        match proposal {
            ResourceInterruptProposal::MigrateToBackground {
                pid,
                name,
                start_sec,
                start_usec,
            } => self.migrate(pid, name, start_sec, start_usec),
            ResourceInterruptProposal::Freeze {
                pid,
                name,
                start_sec,
                start_usec,
            } => self.freeze(pid, name, start_sec, start_usec),
            ResourceInterruptProposal::RestoreScheduling {
                pid,
                name,
                start_sec,
                start_usec,
            } => self.restore_scheduling(pid, name, start_sec, start_usec),
            ResourceInterruptProposal::Unfreeze {
                pid,
                name,
                start_sec,
                start_usec,
                reason,
            } => self.unfreeze(pid, name, start_sec, start_usec, reason),
        }
    }

    fn authority_denial(
        &self,
        proposal: &ResourceInterruptProposal,
    ) -> Option<CycleDecisionEvents> {
        match ActuationBroker::from_runtime(self.caps, self.dry_run).mode() {
            BrokerMode::InProcessRoot => None,
            BrokerMode::DryRun => Some(self.single(
                proposal.action_key(),
                proposal.pid(),
                ActuatorDecisionOutcome::NoOp,
                "dry-run: resource-interrupt proposal not executed",
            )),
            BrokerMode::Denied => Some(self.single(
                proposal.action_key(),
                proposal.pid(),
                ActuatorDecisionOutcome::Rejected,
                "actuation broker denied: root authority mismatch",
            )),
        }
    }

    fn single(
        &self,
        action_key: &str,
        pid: u32,
        outcome: ActuatorDecisionOutcome,
        detail: impl Into<String>,
    ) -> CycleDecisionEvents {
        let mut events = CycleDecisionEvents::default();
        events.push(ActuatorDecisionEvent::local(
            action_key,
            format!("pid:{pid}"),
            self.cycle,
            outcome,
            "resource-interrupt-main-loop",
            detail,
        ));
        events
    }

    fn checked_identity(
        &self,
        action_key: &str,
        pid: u32,
        name: &str,
        start_sec: u64,
        start_usec: u64,
    ) -> Result<ProcessIdentity, CycleDecisionEvents> {
        let Some(identity) = ProcessIdentity::from_pid(pid) else {
            return Err(self.single(
                action_key,
                pid,
                ActuatorDecisionOutcome::NoOp,
                "process exited before proposal execution",
            ));
        };
        let expected_name = (!name.is_empty()).then_some(name);
        if !identity.matches_exact(expected_name, start_sec, start_usec) {
            return Err(self.single(
                action_key,
                pid,
                ActuatorDecisionOutcome::Blocked,
                "stale process identity before proposal execution",
            ));
        }
        Ok(identity)
    }

    fn migrate(
        &mut self,
        pid: u32,
        name: String,
        start_sec: u64,
        start_usec: u64,
    ) -> CycleDecisionEvents {
        let action_key = if self.caps.can_taskpolicy {
            "thermal_interrupt:mach_tier_background"
        } else {
            "thermal_interrupt:darwin_bg_enable"
        };
        if self
            .state
            .resource_interrupt
            .interrupt_migrated_pids
            .lock_recover()
            .contains(&pid)
        {
            return self.single(
                action_key,
                pid,
                ActuatorDecisionOutcome::NoOp,
                "resource-interrupt scheduling effect already tracked",
            );
        }
        if !migrated_effect_slot_admissible(
            has_global_recorded_effect_slot(&AppliedEffect::MachTier { pid })
                || has_global_recorded_effect_slot(&AppliedEffect::DarwinBg { pid }),
        ) {
            return self.single(
                action_key,
                pid,
                ActuatorDecisionOutcome::Blocked,
                "existing durable scheduling rollback occupies this PID; no reapply",
            );
        }
        if self.state.frozen_state.lock_recover().contains_key(&pid) {
            return self.single(
                action_key,
                pid,
                ActuatorDecisionOutcome::NoOp,
                "freeze takes precedence over scheduling migration",
            );
        }
        let identity = match self.checked_identity(action_key, pid, &name, start_sec, start_usec) {
            Ok(identity) => identity,
            Err(events) => return events,
        };
        if is_protected_name(&identity.name)
            || apollo_engine::engine::process_identity::is_apple_platform_process(pid)
        {
            return self.single(
                action_key,
                pid,
                ActuatorDecisionOutcome::Blocked,
                "protected process at main-loop execution boundary",
            );
        }
        if let Err(blocker) = self.continuity_guardian.authorize_direct_effect(
            ActionRisk::SoftReversible,
            DirectActionTarget {
                pid,
                start_sec: identity.start_sec,
                start_usec: identity.start_usec,
            },
            AuthorityPurpose::Normal,
        ) {
            return self.single(
                action_key,
                pid,
                ActuatorDecisionOutcome::Blocked,
                format!("continuity-guardian:{}", blocker.as_str()),
            );
        }
        if !native_migration_has_durable_prewrite(self.caps.can_taskpolicy) {
            return self.single(
                action_key,
                pid,
                ActuatorDecisionOutcome::Blocked,
                "MachTier/DarwinBg native preimage and durable prewrite rollback unavailable",
            );
        }

        let (outcome, detail, effect) = if self.caps.can_taskpolicy {
            let effect = Effect::SetMachPolicy {
                pid,
                start_sec: identity.start_sec,
                policy: MachPolicyKind::Background,
            };
            let precondition = PreCondition {
                pid_identity: Some((pid, identity.start_sec, identity.start_usec)),
                require_not_protected: true,
                ..PreCondition::default()
            };
            let effector = MachPolicyEffector::new(self.state.mach_qos.clone());
            match mediate(&effect, &precondition, &effector) {
                Ok(receipt) => {
                    let native = MachQoSManager::native_tier_matches_for_birth(
                        pid,
                        (identity.start_sec, identity.start_usec),
                        SchedulingTier::Background,
                    );
                    let (outcome, backstop_required) =
                        migration_apply_receipt(receipt.applied_count > 0, native);
                    let detail = match outcome {
                        ActuatorDecisionOutcome::Applied => "Mach background tier physically verified",
                        ActuatorDecisionOutcome::NoOp => "Mach background tier already physically verified",
                        ActuatorDecisionOutcome::Failed => "Mach background syscall/cache contradicted by native readback",
                        _ => "Mach background physical readback unavailable; undo retained if mutated",
                    };
                    (
                        outcome,
                        detail.to_string(),
                        backstop_required.then_some(AppliedEffect::MachTier { pid }),
                    )
                }
                Err(error) => (
                    mediator_outcome(&error),
                    format!("Mach background tier failed: {error:?}"),
                    None,
                ),
            }
        } else if apply_io_tier(pid, IOTier::Passive) {
            (
                ActuatorDecisionOutcome::Applied,
                "Darwin background priority applied".to_string(),
                Some(AppliedEffect::DarwinBg { pid }),
            )
        } else {
            (
                ActuatorDecisionOutcome::Failed,
                format!("setpriority failed: {}", std::io::Error::last_os_error()),
                None,
            )
        };

        if let Some(effect) = effect {
            record_global(
                effect,
                DEFAULT_TTL,
                (identity.start_sec, identity.start_usec),
                MIGRATION_OWNER,
            );
            self.state
                .resource_interrupt
                .interrupt_migrated_pids
                .lock_recover()
                .insert(pid);
            self.state
                .resource_interrupt
                .total_migrated
                .fetch_add(1, Ordering::Relaxed);
        }
        self.single(action_key, pid, outcome, detail)
    }

    fn freeze(
        &mut self,
        pid: u32,
        name: String,
        start_sec: u64,
        start_usec: u64,
    ) -> CycleDecisionEvents {
        const ACTION_KEY: &str = "thermal_interrupt:freeze";
        let identity = match self.checked_identity(ACTION_KEY, pid, &name, start_sec, start_usec) {
            Ok(identity) => identity,
            Err(events) => return events,
        };
        if self.state.frozen_state.lock_recover().contains_key(&pid) {
            return self.single(
                ACTION_KEY,
                pid,
                ActuatorDecisionOutcome::NoOp,
                "process already frozen",
            );
        }

        let mut frozen: HashSet<u32> = self
            .state
            .frozen_state
            .lock_recover()
            .keys()
            .copied()
            .collect();
        let (learned_protected, learned_interactive) = {
            let policy = self.state.policy.lock_recover();
            (
                policy.learned_policy.protected_patterns.clone(),
                policy.learned_policy.interactive_patterns.clone(),
            )
        };

        // Sentinel freeze historically meant one SIGSTOP. Keep that exact
        // surface while using the broker's safety, identity, and saga path;
        // scheduling migration has its own independently receipted proposal.
        let mut freeze_caps = self.caps.clone();
        freeze_caps.can_memorystatus = false;
        freeze_caps.can_taskpolicy = false;
        let execution =
            ActuationBroker::from_runtime(&freeze_caps, false).execute(ActuationRequest {
                actions: vec![RootAction::FreezeProcess {
                    pid,
                    name: identity.name.clone(),
                    reason: "resource interrupt emergency".to_string(),
                    decision_reason: DecisionReason::CriticalBypass,
                    start_sec: identity.start_sec,
                    start_usec: identity.start_usec,
                }],
                caps: &freeze_caps,
                journal_path: self.journal_path,
                frozen: &mut frozen,
                learned_protected: learned_protected.as_slice(),
                learned_interactive: learned_interactive.as_slice(),
                qos_mgr: None,
                async_commands: None,
                memory_pressure: self.memory_pressure,
                thrashing_score: 0.0,
                coalition_guard: None,
                cpu_pegged_fraction: 0.0,
                continuity: BrokerContinuity::Guarded {
                    guardian: self.continuity_guardian,
                    purpose: AuthorityPurpose::Normal,
                },
            });
        let broker_event = execution.outcomes.decision_events.as_slice().first();
        let outcome = broker_event
            .map(|event| event.outcome)
            .unwrap_or(ActuatorDecisionOutcome::Failed);
        let detail = broker_event
            .map(|event| event.detail.clone())
            .unwrap_or_else(|| "actuation broker returned no freeze receipt".to_string());

        if execution.outcomes.newly_frozen_pids.contains(&pid) {
            let original_jetsam_priority = execution
                .outcomes
                .newly_frozen_identity
                .iter()
                .find(|(frozen_pid, _, _, _)| *frozen_pid == pid)
                .and_then(|(_, _, _, priority)| *priority);
            self.state
                .resource_interrupt
                .interrupt_frozen_pids
                .lock_recover()
                .insert(pid);
            let mut frozen_state = self.state.frozen_state.lock_recover();
            frozen_state.insert(
                pid,
                FrozenEntry {
                    frozen_at: Utc::now(),
                    source: FreezeSource::Sentinel,
                    pressure_at_freeze: self.memory_pressure,
                    process_name: Some(identity.name),
                    start_sec: identity.start_sec,
                    start_usec: Some(identity.start_usec),
                    original_jetsam_priority,
                },
            );
            write_frozen_state(self.frozen_state_path, &frozen_state);
            self.state
                .resource_interrupt
                .total_frozen
                .fetch_add(1, Ordering::Relaxed);
            let mut metrics = self.state.metrics.lock_recover();
            metrics.metrics.freezes_applied = metrics.metrics.freezes_applied.saturating_add(1);
        }

        self.single(ACTION_KEY, pid, outcome, detail)
    }

    fn restore_scheduling(
        &mut self,
        pid: u32,
        name: String,
        start_sec: u64,
        start_usec: u64,
    ) -> CycleDecisionEvents {
        let mach = AppliedEffect::MachTier { pid };
        let darwin = AppliedEffect::DarwinBg { pid };
        let mach_owned = is_global_owner(&mach, MIGRATION_OWNER);
        let darwin_owned = is_global_owner(&darwin, MIGRATION_OWNER);
        let action_key = if mach_owned || is_global_tracked(&mach) {
            "thermal_interrupt:mach_tier_restore"
        } else if darwin_owned || is_global_tracked(&darwin) {
            "thermal_interrupt:darwin_bg_restore"
        } else {
            "thermal_interrupt:qos_restore"
        };

        if !self
            .state
            .resource_interrupt
            .interrupt_migrated_pids
            .lock_recover()
            .contains(&pid)
        {
            return self.single(
                action_key,
                pid,
                ActuatorDecisionOutcome::NoOp,
                "scheduling migration already resolved",
            );
        }

        let identity = match ProcessIdentity::from_pid(pid) {
            Some(identity)
                if identity.matches_exact(
                    (!name.is_empty()).then_some(name.as_str()),
                    start_sec,
                    start_usec,
                ) =>
            {
                identity
            }
            Some(other) => {
                if !confirmed_migration_birth_replaced(
                    Some((other.start_sec, other.start_usec)),
                    (start_sec, start_usec),
                ) {
                    return self.single(
                        action_key,
                        pid,
                        ActuatorDecisionOutcome::Blocked,
                        "identity/name mismatch without different PID birth proof; undo retained",
                    );
                }
                let released = self.finish_migration(pid, &mach, &darwin, (start_sec, start_usec));
                return self.single(
                    action_key,
                    pid,
                    ActuatorDecisionOutcome::Blocked,
                    if released {
                        "stale process identity; exact old scheduling ownership retired"
                    } else {
                        "stale process identity; newer birth and durable undo retained"
                    },
                );
            }
            None => {
                // Proc inspection may be unavailable because of races,
                // entitlements or an exited process. Unlike an independently
                // verified DIFFERENT birth, None cannot distinguish those
                // cases. EffectLedger's own Gone/Unavailable reconciliation
                // performs the later definitive cleanup; keep this backstop.
                return self.single(
                    action_key,
                    pid,
                    ActuatorDecisionOutcome::Blocked,
                    "process identity unavailable, not confirmed exited; durable undo retained",
                );
            }
        };

        let birth = (identity.start_sec, identity.start_usec);
        let mach_owned = is_global_owner_for_birth(&mach, MIGRATION_OWNER, birth);
        let darwin_owned = is_global_owner_for_birth(&darwin, MIGRATION_OWNER, birth);
        let (outcome, detail, resolved) = if mach_owned {
            if let Err(blocker) = self.continuity_guardian.authorize_direct_effect(
                ActionRisk::Restorative,
                DirectActionTarget {
                    pid,
                    start_sec: identity.start_sec,
                    start_usec: identity.start_usec,
                },
                AuthorityPurpose::Restore,
            ) {
                return self.single(
                    action_key,
                    pid,
                    ActuatorDecisionOutcome::Blocked,
                    format!("continuity-guardian:{}", blocker.as_str()),
                );
            }
            // The mediator's ordinary setter may return a *cached* NoOp for
            // Normal. Undo must always attempt its native restore and then
            // independently read XNU's task-category policy for this birth.
            // Never count a cache hint or syscall exit as a physical ACK.
            let (native_write, disposition) =
                self.state.mach_qos.lock_recover().restore_tier_audited_if(
                    pid,
                    SchedulingTier::Normal,
                    || apollo_engine::engine::daemon_helpers::pid_start_time(pid) == birth,
                );
            let (outcome, resolved) = match disposition {
                QoSAuditDisposition::Applied | QoSAuditDisposition::NoOp => {
                    migration_restore_receipt(
                        native_write.mutated,
                        MachQoSManager::native_tier_matches_for_birth(
                            pid,
                            birth,
                            SchedulingTier::Normal,
                        ),
                    )
                }
                QoSAuditDisposition::Blocked => (ActuatorDecisionOutcome::Blocked, false),
                QoSAuditDisposition::Failed => (ActuatorDecisionOutcome::Failed, false),
            };
            let detail = match outcome {
                ActuatorDecisionOutcome::Reverted => {
                    "Mach tier physically restored to normal".to_string()
                }
                ActuatorDecisionOutcome::NoOp => {
                    "Mach tier independently verified normal".to_string()
                }
                ActuatorDecisionOutcome::Failed => format!(
                    "Mach normal-tier restore failed or native readback contradicted: {:?}",
                    native_write.error
                ),
                _ => {
                    "Mach normal-tier write/readback unavailable; durable undo retained".to_string()
                }
            };
            (outcome, detail, resolved)
        } else if darwin_owned {
            if let Err(blocker) = self.continuity_guardian.authorize_direct_effect(
                ActionRisk::Restorative,
                DirectActionTarget {
                    pid,
                    start_sec: identity.start_sec,
                    start_usec: identity.start_usec,
                },
                AuthorityPurpose::Restore,
            ) {
                return self.single(
                    action_key,
                    pid,
                    ActuatorDecisionOutcome::Blocked,
                    format!("continuity-guardian:{}", blocker.as_str()),
                );
            }
            if apollo_engine::engine::daemon_helpers::pid_start_time(pid) != birth {
                return self.single(
                    action_key,
                    pid,
                    ActuatorDecisionOutcome::Blocked,
                    "process identity changed before Darwin background restoration",
                );
            }
            if apply_io_tier(pid, IOTier::Standard) {
                (
                    ActuatorDecisionOutcome::Reverted,
                    "Darwin background priority cleared".to_string(),
                    true,
                )
            } else {
                (
                    ActuatorDecisionOutcome::Failed,
                    format!(
                        "setpriority restore failed: {}",
                        std::io::Error::last_os_error()
                    ),
                    false,
                )
            }
        } else if is_global_tracked(&mach) || is_global_tracked(&darwin) {
            (
                ActuatorDecisionOutcome::Blocked,
                "migration ownership transferred; restore suppressed".to_string(),
                true,
            )
        } else {
            (
                ActuatorDecisionOutcome::NoOp,
                "migration already resolved by TTL reconciliation".to_string(),
                true,
            )
        };

        if resolved && !self.finish_migration(pid, &mach, &darwin, birth) {
            return self.single(
                action_key,
                pid,
                ActuatorDecisionOutcome::Blocked,
                "physical restoration could not reconcile exact durable ownership",
            );
        }
        self.single(action_key, pid, outcome, detail)
    }

    fn finish_migration(
        &self,
        pid: u32,
        mach: &AppliedEffect,
        darwin: &AppliedEffect,
        expected_birth: (u64, u64),
    ) -> bool {
        // A stale queued A restore can arrive after B reuses the SAME PID
        // and has already received its own reversible Mach/Darwin effect.
        // Snapshot ownership by *stored birth*, not by current PID probe.
        let mach_owner_birth = global_owner_birth_for_justification(mach, MIGRATION_OWNER);
        let darwin_owner_birth = global_owner_birth_for_justification(darwin, MIGRATION_OWNER);
        if !migration_marker_release_allowed(expected_birth, mach_owner_birth, darwin_owner_birth) {
            // Do not drop even the PID-level sentinel marker: it may now be
            // B's only route to exact restoration. Never erase B's durable
            // obligation merely because A's receipt has reached the owner.
            return false;
        }
        // Compare-and-remove under the EffectLedger's lock. A concurrent
        // replacement of the same PID/effect/justification is not deleted.
        let mach_settled = mach_owner_birth != Some(expected_birth)
            || forget_global_if_justification_and_birth(mach, MIGRATION_OWNER, expected_birth);
        let darwin_settled = darwin_owner_birth != Some(expected_birth)
            || forget_global_if_justification_and_birth(darwin, MIGRATION_OWNER, expected_birth);
        if !mach_settled || !darwin_settled {
            return false;
        }
        self.state
            .resource_interrupt
            .interrupt_migrated_pids
            .lock_recover()
            .remove(&pid);
        true
    }

    fn unfreeze(
        &mut self,
        pid: u32,
        name: String,
        start_sec: u64,
        start_usec: u64,
        reason: ResourceInterruptUnfreezeReason,
    ) -> CycleDecisionEvents {
        let action_key = match reason {
            ResourceInterruptUnfreezeReason::Foreground => "thermal_interrupt:foreground_sigcont",
            ResourceInterruptUnfreezeReason::Recovery => "thermal_interrupt:sigcont_recovery",
        };
        let entry = self.state.frozen_state.lock_recover().get(&pid).cloned();
        let interrupt_owned = self
            .state
            .resource_interrupt
            .interrupt_frozen_pids
            .lock_recover()
            .contains(&pid);
        if entry.is_none() && !interrupt_owned {
            return self.single(
                action_key,
                pid,
                ActuatorDecisionOutcome::NoOp,
                "freeze ownership already resolved",
            );
        }
        if reason == ResourceInterruptUnfreezeReason::Recovery
            && entry
                .as_ref()
                .is_some_and(|entry| entry.source != FreezeSource::Sentinel)
        {
            self.state
                .resource_interrupt
                .interrupt_frozen_pids
                .lock_recover()
                .remove(&pid);
            return self.single(
                action_key,
                pid,
                ActuatorDecisionOutcome::Blocked,
                "freeze ownership transferred; SIGCONT suppressed",
            );
        }

        let Some(identity) = entry.as_ref().and_then(|entry| {
            apollo_engine::engine::daemon_helpers::frozen_process_identity(pid, entry)
        }) else {
            if entry.as_ref().is_none_or(|e| {
                apollo_engine::engine::daemon_helpers::frozen_birth_definitively_stale(
                    pid,
                    e.start_sec,
                    e.start_usec,
                )
            }) {
                self.finish_unfreeze(pid, entry.as_ref());
            }
            return self.single(
                action_key,
                pid,
                ActuatorDecisionOutcome::Blocked,
                "missing or stale freeze ownership; SIGCONT suppressed",
            );
        };
        if start_sec == 0
            || identity.start_usec != start_usec
            || !identity.matches_exact(
                (!name.is_empty()).then_some(name.as_str()),
                start_sec,
                start_usec,
            )
        {
            return self.single(
                action_key,
                pid,
                ActuatorDecisionOutcome::Blocked,
                "stale thaw proposal; current freeze ownership retained",
            );
        }

        let effect = Effect::SigCont {
            pid,
            start_sec: identity.start_sec,
        };
        let precondition = PreCondition {
            pid_identity: Some((pid, identity.start_sec, identity.start_usec)),
            ..PreCondition::default()
        };
        if let Err(blocker) = self.continuity_guardian.authorize_direct_effect(
            ActionRisk::Restorative,
            DirectActionTarget {
                pid,
                start_sec: identity.start_sec,
                start_usec: identity.start_usec,
            },
            AuthorityPurpose::Restore,
        ) {
            return self.single(
                action_key,
                pid,
                ActuatorDecisionOutcome::Blocked,
                format!("continuity-guardian:{}", blocker.as_str()),
            );
        }
        if !identity.is_still_valid() {
            if apollo_engine::engine::daemon_helpers::frozen_birth_definitively_stale(
                pid,
                identity.start_sec,
                Some(identity.start_usec),
            ) {
                self.finish_unfreeze(pid, entry.as_ref());
            }
            return self.single(
                action_key,
                pid,
                ActuatorDecisionOutcome::Blocked,
                "process changed before SIGCONT",
            );
        }
        match mediate(&effect, &precondition, &SignalEffector) {
            Ok(receipt) if receipt.applied_count > 0 => {
                self.finish_unfreeze(pid, entry.as_ref());
                self.state
                    .resource_interrupt
                    .total_recoveries
                    .fetch_add(1, Ordering::Relaxed);
                let mut metrics = self.state.metrics.lock_recover();
                metrics.metrics.unfreezes_applied =
                    metrics.metrics.unfreezes_applied.saturating_add(1);
                self.single(
                    action_key,
                    pid,
                    ActuatorDecisionOutcome::Reverted,
                    "verified SIGCONT applied",
                )
            }
            Ok(_) => self.single(
                action_key,
                pid,
                ActuatorDecisionOutcome::NoOp,
                "SIGCONT produced no mutation",
            ),
            Err(error) => self.single(
                action_key,
                pid,
                mediator_outcome(&error),
                format!("SIGCONT failed: {error:?}"),
            ),
        }
    }

    fn finish_unfreeze(&self, pid: u32, entry: Option<&FrozenEntry>) {
        self.state
            .resource_interrupt
            .interrupt_frozen_pids
            .lock_recover()
            .remove(&pid);
        if entry.is_some() {
            let mut frozen_state = self.state.frozen_state.lock_recover();
            frozen_state.remove(&pid);
            write_frozen_state(self.frozen_state_path, &frozen_state);
        }
    }
}

fn mediator_outcome(error: &BlockReason) -> ActuatorDecisionOutcome {
    match error {
        BlockReason::NoOpDetected => ActuatorDecisionOutcome::NoOp,
        BlockReason::OsError { .. } => ActuatorDecisionOutcome::Failed,
        BlockReason::IdentityMismatch { .. }
        | BlockReason::PreconditionViolated { .. }
        | BlockReason::ProcessProtected { .. }
        | BlockReason::BudgetExhausted { .. }
        | BlockReason::GateRejected { .. } => ActuatorDecisionOutcome::Blocked,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn pass21_thermal_migration_must_not_write_before_durable_xnu_preimage() {
        use super::native_migration_has_durable_prewrite;
        assert!(
            !native_migration_has_durable_prewrite(true),
            "MachTier/DarwinBg preflight ownership cannot replace a fsynced preimage"
        );
        assert!(
            !native_migration_has_durable_prewrite(false),
            "absent task-policy capability does not license an unjournaled DarwinBg write"
        );
    }
    use super::*;

    #[test]
    fn restored_mach_undo_reserves_pid_actuator_slot_before_new_migration() {
        use apollo_engine::engine::effect_ledger::EffectLedger;
        let old = (1_100_020, 19);
        let new = (1_100_021, 27);
        let pid = 75_410;
        let effect = AppliedEffect::MachTier { pid };
        let mut previous = EffectLedger::new();
        previous.record(effect, DEFAULT_TTL, old, MIGRATION_OWNER);
        let (restored, stats) = EffectLedger::restore(previous.persisted());
        assert_eq!(stats.restored, 1);
        assert!(restored.has_recorded_effect_slot(&effect));
        assert!(
            !migrated_effect_slot_admissible(restored.has_recorded_effect_slot(&effect)),
            "loss of in-memory PID marker after restart must not permit overwriting old undo"
        );
        // Even when the new process B has a different birth, old A's undo
        // cannot be overwritten before a separate verified terminal.
        assert_ne!(old, new);
        assert_eq!(restored.len(), 1);
        assert!(!migrated_effect_slot_admissible(
            restored.has_recorded_effect_slot(&effect)
        ));
        // Once a separate verified reconciliation has retired the old
        // effect slot, a new migration has an unoccupied ledger again.
        let reconciled = EffectLedger::new();
        assert!(migrated_effect_slot_admissible(
            reconciled.has_recorded_effect_slot(&effect)
        ));
        let unrelated = AppliedEffect::DarwinBg { pid: pid + 1 };
        assert!(migrated_effect_slot_admissible(
            reconciled.has_recorded_effect_slot(&unrelated)
        ));
    }

    #[test]
    fn unavailable_pid_identity_does_not_retire_thermal_migration_undo_on_replay() {
        use apollo_engine::engine::effect_ledger::EffectLedger;
        let pid = 75_411;
        let birth = (1_300_020, 43);
        let mut before = EffectLedger::new();
        let effect = AppliedEffect::MachTier { pid };
        before.record(effect, DEFAULT_TTL, birth, MIGRATION_OWNER);
        let (after_restart, restored) = EffectLedger::restore(before.persisted());
        assert_eq!(restored.restored, 1);
        assert!(after_restart.has_recorded_effect_slot(&effect));

        assert!(
            !confirmed_migration_birth_replaced(None, birth),
            "probe unavailable is neither positive death proof nor physical Reverted"
        );
        assert!(after_restart.has_recorded_effect_slot(&effect));
        assert!(
            confirmed_migration_birth_replaced(Some((birth.0 + 1, birth.1)), birth),
            "a real independent different birth proves numeric PID reuse"
        );
        assert!(
            !confirmed_migration_birth_replaced(Some(birth), birth),
            "the original live process must restore through XNU readback"
        );
    }

    #[test]
    fn mach_migration_requires_independent_native_ack_for_credit_and_durable_undo_retirement() {
        // Syscall exited successfully, but kernel still reports the wrong tier.
        assert_eq!(
            migration_apply_receipt(true, Some(false)),
            (ActuatorDecisionOutcome::Failed, true),
            "do not publish Applied; keep a possible mutation's physical undo"
        );
        assert_eq!(
            migration_apply_receipt(true, None),
            (ActuatorDecisionOutcome::Blocked, true),
            "unreadable native policy cannot grant causal credit or erase undo"
        );
        assert_eq!(
            migration_apply_receipt(true, Some(true)),
            (ActuatorDecisionOutcome::Applied, true),
            "the legitimate same-birth Mach readback permits Applied"
        );
        assert_eq!(
            migration_restore_receipt(true, None),
            (ActuatorDecisionOutcome::Blocked, false),
            "a completed syscall without readback leaves the obligation live"
        );
        assert_eq!(
            migration_restore_receipt(true, Some(false)),
            (ActuatorDecisionOutcome::Failed, false),
            "a contradictory native policy is not Reverted"
        );
        assert_eq!(
            migration_restore_receipt(false, Some(false)),
            (ActuatorDecisionOutcome::Failed, false),
            "a cached NoOp never proves the physical tier"
        );
        assert_eq!(
            migration_restore_receipt(false, None),
            (ActuatorDecisionOutcome::Blocked, false),
            "unavailable native readback cannot clear durable undo"
        );
        assert_eq!(
            migration_restore_receipt(true, Some(true)),
            (ActuatorDecisionOutcome::Reverted, true),
            "a real write and same-birth normal readback complete restore"
        );
        assert_eq!(
            migration_restore_receipt(false, Some(true)),
            (ActuatorDecisionOutcome::NoOp, true),
            "a verified physically normal tier is safe to settle as NoOp"
        );
    }

    #[test]
    fn unreadable_native_mach_receipt_preserves_undo_across_checkpoint_replay() {
        use apollo_engine::engine::effect_ledger::{EffectLedger, EffectLedgerPersisted};

        let pid = 487_009;
        let birth = (1_880_000, 92);
        let effect = AppliedEffect::MachTier { pid };
        let (credit, owes_undo) = migration_apply_receipt(true, None);
        assert_eq!(credit, ActuatorDecisionOutcome::Blocked);
        assert!(owes_undo);

        // Deterministic contract fixture: no kernel call or real process.
        // The producer must still persist the exact physical undo when an
        // accepted mutation lacks a verifiable post-write Mach readback.
        let mut ledger = EffectLedger::new();
        ledger.record(effect, DEFAULT_TTL, birth, MIGRATION_OWNER);
        let persisted = ledger.persisted();
        let encoded = serde_json::to_vec(&persisted).unwrap();
        let visible: serde_json::Value = serde_json::from_slice(&encoded).unwrap();
        assert_eq!(visible["entries"].as_array().unwrap().len(), 1);
        assert_eq!(visible["entries"][0]["start_sec"].as_u64(), Some(birth.0));
        assert_eq!(visible["entries"][0]["start_usec"].as_u64(), Some(birth.1));
        let replayed: EffectLedgerPersisted = serde_json::from_slice(&encoded).unwrap();
        let (after_restart, stats) = EffectLedger::restore(replayed);
        assert_eq!(stats.restored, 1);
        assert_eq!(after_restart.len(), 1);

        let (without_ack, complete) = migration_restore_receipt(true, None);
        assert_eq!(without_ack, ActuatorDecisionOutcome::Blocked);
        assert!(!complete);
        assert_eq!(
            after_restart.len(),
            1,
            "replay retains undo until native ACK"
        );
    }

    #[test]
    fn syscall_failure_maps_to_failed_receipt() {
        let error = BlockReason::OsError {
            errno: libc::EPERM,
            context: "test".to_string(),
        };
        assert_eq!(mediator_outcome(&error), ActuatorDecisionOutcome::Failed);
    }

    #[test]
    fn identity_veto_maps_to_blocked_receipt() {
        let error = BlockReason::IdentityMismatch {
            pid: 42,
            expected_start_sec: 1,
        };
        assert_eq!(mediator_outcome(&error), ActuatorDecisionOutcome::Blocked);
    }

    #[test]
    fn missing_direct_vm_blocks_new_freeze_but_never_strands_durable_recovery() {
        assert!(native_vm_freeze_gate(0.65, true));
        assert!(native_vm_freeze_gate(0.65, false));
        assert!(!native_vm_freeze_gate(f64::NAN, true));
        assert!(!native_vm_freeze_gate(f64::INFINITY, true));
        assert!(native_vm_freeze_gate(f64::NAN, false));
    }

    #[test]
    fn delayed_restore_of_old_pid_birth_must_not_delete_new_migration_undo() {
        let old = (1234, 12);
        let new = (1235, 34);
        let pid = 4312_u32;
        // A migrated, exits, B reuses PID and acquires its OWN reversible
        // effect. A replayed A restore must not erase B's durable undo even
        // though both effects share the MIGRATION_OWNER justification.
        let mut marker = HashSet::from([pid]);
        if migration_marker_release_allowed(old, Some(new), None) {
            marker.remove(&pid);
        }
        assert!(
            marker.contains(&pid),
            "stale restore stole the new birth's PID owner"
        );
        assert!(!migration_marker_release_allowed(old, None, Some(new)));
        assert!(migration_marker_release_allowed(new, Some(new), None));
        assert!(migration_marker_release_allowed(old, Some(old), None));
        assert!(migration_marker_release_allowed(old, None, None));
        assert!(!migration_marker_release_allowed((0, 0), None, None));
    }
}

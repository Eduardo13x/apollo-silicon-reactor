//! Randomized omission of an already-admitted discretionary boost. No actuator
//! lives here. Measurements and every undo must come back from real producers.

use serde::{Deserialize, Serialize};

use crate::engine::decision_ledger::{
    ActuatorDecisionOutcome, DecisionId, ExecutionDisposition, ResolvedDecisionEpisode,
};
use crate::engine::effect_ledger::{AppliedEffect, ReconcileDisposition, ReconcileReceipt};
use crate::engine::exploration_scheduler::ExplorationGates;
use crate::engine::microexperiment_lab::PairGates;
use crate::engine::sequential_benefit::{
    BenefitObservation, SequentialBenefitStatus, SequentialBenefitVerifier,
};
use crate::engine::telemetry_medallion::{LabUtilitySample, BOOST_HORIZON_CYCLES};
use crate::engine::world_state::WorldIdentity;

pub const BOOST_TRIAL_KEY: &str = "boost:nice-only";
const DEADLINE: u64 = 240;
const POLICY_VERSION: u32 = 1;
const MAX_EFFECTS: usize = 7;

pub fn gates_allow(gates: &ExplorationGates) -> bool {
    crate::engine::exploration_scheduler::first_safety_gate_blocker(gates).is_ok()
        && !gates.target_foreground
        && !gates.target_launching
        && !gates.interactive_lease_active
        && !gates.coalition_conflict
        && !gates.recovery_required
        && !gates.effect_owner_conflict
}

/// Boost has its own receipt path. Share the safety policy, not the Lab's
/// separate proof that its endpoint can close a different family's experiment.
pub fn admission_blocker(
    policy: PairGates,
    environment: ExplorationGates,
    world: Option<WorldIdentity>,
    dry_run: bool,
) -> Option<&'static str> {
    if dry_run {
        return Some("dry-run");
    }
    let Some(world) = world.filter(|w| w.daemon_epoch > 0 && w.revision > 0) else {
        return Some("world-unavailable");
    };
    if world.kill_switch || world.sleeping {
        return Some("lifecycle");
    }
    policy
        .status()
        .blocker_label()
        .or_else(|| (!gates_allow(&environment)).then_some("sensitive-or-unavailable-context"))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoostScope {
    pub pid: u32,
    pub start_sec: u64,
    pub start_usec: u64,
    pub action_key: String,
}

#[derive(Debug, Clone, Copy)]
pub struct TrialContext {
    pub world: WorldIdentity,
    pub activity_hash: u64,
    pub stratum_hash: u64,
    pub healthy: bool,
}

impl TrialContext {
    fn compatible(self, other: Self) -> bool {
        self.authority_compatible(other) && self.stratum_hash == other.stratum_hash
    }

    fn authority_compatible(self, other: Self) -> bool {
        self.healthy
            && other.healthy
            && self.stratum_hash != 0
            && self.activity_hash != 0
            && self.activity_hash == other.activity_hash
            && self.world.daemon_epoch == other.world.daemon_epoch
            && self.world.capability_revision == other.world.capability_revision
            && self.world.session_revision == other.world.session_revision
            && self.world.thermal_revision == other.world.thermal_revision
            && self.world.workload_id == other.world.workload_id
            && !other.world.kill_switch
            && !other.world.sleeping
            && other.world.revision >= self.world.revision
    }
}

#[derive(Debug, Clone, Copy)]
pub struct BoostAssignment {
    pub correlation: u64,
    pub withhold: bool,
}

#[derive(Debug, Clone)]
struct Arm {
    assignment: BoostAssignment,
    start: u64,
    sample: Option<LabUtilitySample>,
    receipted: bool,
    decision: Option<DecisionId>,
    effects: Vec<AppliedEffect>,
    restored: Vec<AppliedEffect>,
}

impl Arm {
    fn complete(&self, effects_clear: bool) -> bool {
        self.sample.is_some()
            && self.receipted
            && effects_clear
            && (self.assignment.withhold
                || (!self.effects.is_empty() && self.effects.len() == self.restored.len()))
    }
}

#[derive(Debug, Clone)]
struct Trial {
    scope: BoostScope,
    context: TrialContext,
    sequence: u64,
    opened: u64,
    first: Arm,
    second: Option<Arm>,
    effects_clear: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct BoostTrialStatus {
    pub enabled: bool,
    pub state: String,
    pub blocker: String,
    pub eligible: u64,
    pub sampled: u64,
    pub completed: u64,
    pub censored: u64,
    pub last_censor: String,
    pub verification: SequentialBenefitStatus,
}

#[derive(Debug, Clone)]
pub struct BoostTrial {
    epoch: u64,
    rng: u64,
    sequence: u64,
    enabled: bool,
    open: Option<Trial>,
    counts: BoostTrialStatus,
    verifier: SequentialBenefitVerifier,
}

impl Default for BoostTrial {
    fn default() -> Self {
        Self::new(0)
    }
}

impl BoostTrial {
    pub fn new(epoch: u64) -> Self {
        Self {
            epoch,
            rng: epoch | 1,
            sequence: 0,
            enabled: false,
            open: None,
            counts: BoostTrialStatus::default(),
            verifier: SequentialBenefitVerifier::new(epoch),
        }
    }

    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
        if !enabled {
            self.cancel("disabled");
        } else {
            self.counts.blocker.clear();
        }
    }

    pub fn note_gate(&mut self, blocker: &str) {
        if self.open.is_none() {
            self.counts.blocker = blocker.chars().take(96).collect();
        }
    }

    pub fn is_open(&self) -> bool {
        self.open.is_some()
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    pub fn target(&self) -> Option<&BoostScope> {
        self.open.as_ref().map(|trial| &trial.scope)
    }

    pub fn cancel(&mut self, cause: &'static str) {
        if self.open.take().is_some() {
            self.counts.censored = self.counts.censored.saturating_add(1);
            self.counts.last_censor = cause.into();
            self.verifier.invalidate(cause);
        }
        self.counts.blocker = cause.into();
    }

    pub fn expire(&mut self, cycle: u64) {
        if self
            .open
            .as_ref()
            .is_some_and(|trial| cycle > trial.opened.saturating_add(DEADLINE))
        {
            self.cancel("deadline");
        }
    }

    pub fn maintain(
        &mut self,
        cycle: u64,
        context: TrialContext,
        identity_valid: bool,
        effects: usize,
    ) {
        self.expire(cycle);
        let Some(trial) = self.open.as_mut() else {
            return;
        };
        if !identity_valid || !trial.context.authority_compatible(context) {
            self.cancel("context-or-identity-changed");
            return;
        }
        trial.effects_clear = effects == 0;
        let active_arm = trial.second.as_ref().unwrap_or(&trial.first);
        if active_arm.assignment.withhold && effects != 0 {
            self.cancel("control-contaminated");
            return;
        }
        self.finish_pair();
    }

    fn random(&mut self) -> u64 {
        self.rng = self.rng.wrapping_add(0x9e3779b97f4a7c15);
        let mut z = self.rng;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d049bb133111eb);
        z ^ (z >> 31)
    }

    /// Called only after admission, with a clear effect ledger. Correlations
    /// are allocated by MicroCanary's common namespace, not invented here.
    pub fn offer(
        &mut self,
        scope: BoostScope,
        context: TrialContext,
        cycle: u64,
        first_correlation: u64,
        second_correlation: u64,
    ) -> Option<BoostAssignment> {
        if !self.enabled || self.epoch == 0 || self.verifier.blocker().is_some() {
            return None;
        }
        if !context.healthy
            || context.world.kill_switch
            || context.world.sleeping
            || context.stratum_hash == 0
            || context.world.daemon_epoch == 0
            || scope.pid == 0
            || scope.start_sec == 0
            || scope.action_key.len() > 96
            || !scope.action_key.starts_with("boost:")
            || first_correlation == 0
            || second_correlation == 0
            || first_correlation == second_correlation
        {
            self.counts.blocker = "ineligible".into();
            return None;
        }
        self.counts.eligible = self.counts.eligible.saturating_add(1);
        if let Some(trial) = self.open.as_mut() {
            if trial.scope != scope
                || !trial.context.compatible(context)
                || trial.second.is_some()
                || !trial.first.complete(trial.effects_clear)
                || cycle <= trial.first.sample?.resolved_cycle
            {
                return None;
            }
            let assignment = BoostAssignment {
                correlation: second_correlation,
                withhold: !trial.first.assignment.withhold,
            };
            trial.second = Some(Self::arm(assignment, cycle));
            return Some(assignment);
        }
        // No burst override: the new family retains its independent 1% cap.
        if self.random() % 1000 >= 10 {
            return None;
        }
        self.sequence = self.sequence.checked_add(1)?;
        let assignment = BoostAssignment {
            correlation: first_correlation,
            withhold: self.random() & 1 == 0,
        };
        self.open = Some(Trial {
            scope,
            context,
            sequence: self.sequence,
            opened: cycle,
            first: Self::arm(assignment, cycle),
            second: None,
            effects_clear: true,
        });
        self.counts.sampled = self.counts.sampled.saturating_add(1);
        self.counts.blocker.clear();
        Some(assignment)
    }

    fn arm(assignment: BoostAssignment, start: u64) -> Arm {
        Arm {
            assignment,
            start,
            sample: None,
            receipted: false,
            decision: None,
            effects: Vec::new(),
            restored: Vec::new(),
        }
    }

    pub fn active_assignment(&self) -> Option<BoostAssignment> {
        self.open
            .as_ref()
            .map(|trial| trial.second.as_ref().unwrap_or(&trial.first).assignment)
    }

    /// Record the actual effect set after execution, never a family guess.
    pub fn dispatched(
        &mut self,
        correlation: u64,
        outcome: ActuatorDecisionOutcome,
        effects: Vec<AppliedEffect>,
    ) {
        let Some(trial) = self.open.as_mut() else {
            return;
        };
        let pid = trial.scope.pid;
        let arm = trial.second.as_mut().unwrap_or(&mut trial.first);
        if arm.assignment.correlation != correlation {
            self.cancel("wrong-dispatch");
            return;
        }
        if arm.assignment.withhold {
            if outcome != ActuatorDecisionOutcome::Blocked || !effects.is_empty() {
                self.cancel("control-not-withheld");
            }
        } else if outcome != ActuatorDecisionOutcome::Applied
            || effects.len() != 1
            || effects.len() > MAX_EFFECTS
            || effects.iter().any(|effect| !matches!(effect, AppliedEffect::Nice { pid: target, .. } if *target == pid))
        {
            self.cancel("treatment-no-exact-undo");
        } else {
            arm.effects = effects;
            trial.effects_clear = false;
        }
    }

    pub fn observe_decisions(&mut self, episodes: &[ResolvedDecisionEpisode]) {
        for episode in episodes {
            let Some(trial) = self.open.as_mut() else {
                break;
            };
            let Some(receipt) = episode.envelope.receipt.as_ref() else {
                continue;
            };
            let correlation = episode.envelope.ledger_correlation;
            let arm = if correlation == Some(trial.first.assignment.correlation) {
                Some(&mut trial.first)
            } else {
                trial
                    .second
                    .as_mut()
                    .filter(|arm| correlation == Some(arm.assignment.correlation))
            };
            if let Some(arm) = arm {
                // Restored contradictory DecisionIds retain descriptive
                // terminals, but never certify a randomized treatment/control.
                if episode.envelope.empirical_conflict {
                    self.cancel("conflicting-receipt-provenance");
                    continue;
                }
                let same_target = episode
                    .envelope
                    .target
                    .rsplit_once("pid:")
                    .is_some_and(|(_, pid)| pid.parse::<u32>().ok() == Some(trial.scope.pid));
                if episode.envelope.action_key != trial.scope.action_key
                    || !same_target
                    || episode.settled_cycle != arm.start
                    || arm.decision.is_some_and(|id| id != episode.id)
                {
                    self.cancel("foreign-receipt");
                    continue;
                }
                let expected = if arm.assignment.withhold {
                    ExecutionDisposition::Blocked
                } else {
                    ExecutionDisposition::Applied
                };
                if receipt.disposition != expected
                    || !receipt
                        .attribution
                        .as_ref()
                        .is_some_and(|a| a.grants_local_authority())
                {
                    self.cancel("receipt-not-comparable");
                    continue;
                }
                arm.receipted = true;
                arm.decision = Some(episode.id);
            } else if matches!(
                receipt.disposition,
                ExecutionDisposition::Applied | ExecutionDisposition::Reverted
            ) || episode
                .envelope
                .target
                .rsplit_once("pid:")
                .is_some_and(|(_, pid)| pid.parse::<u32>().ok() == Some(trial.scope.pid))
            {
                let parent = episode.envelope.hierarchy.parent;
                let own_restore = parent.is_some()
                    && [Some(&trial.first), trial.second.as_ref()]
                        .into_iter()
                        .flatten()
                        .any(|arm| arm.decision == parent);
                if !own_restore {
                    self.cancel("other-intervention");
                }
            }
        }
        self.finish_pair();
    }

    pub fn observe_restore(&mut self, receipt: &ReconcileReceipt) {
        let Some(trial) = self.open.as_mut() else {
            return;
        };
        for arm in std::iter::once(&mut trial.first).chain(trial.second.iter_mut()) {
            if arm.decision.is_none() || arm.decision != receipt.parent_decision_id {
                continue;
            }
            if !arm.effects.contains(&receipt.effect)
                || receipt.disposition != ReconcileDisposition::Reverted
            {
                self.cancel("undo-not-confirmed");
                return;
            }
            if !arm.restored.contains(&receipt.effect) {
                arm.restored.push(receipt.effect);
            }
            return;
        }
    }

    /// Returns true iff this sample belonged to this trial (including censored
    /// samples), so it cannot also be credited to another producer.
    pub fn observe_sample(&mut self, sample: LabUtilitySample) -> bool {
        let Some(trial) = self.open.as_mut() else {
            return false;
        };
        let arm = std::iter::once(&mut trial.first)
            .chain(trial.second.iter_mut())
            .find(|arm| arm.assignment.correlation == sample.decision_id);
        let Some(arm) = arm else {
            return false;
        };
        if sample.confounded
            || !sample.quality.is_finite()
            || sample.quality < 0.85
            || sample.resolved_cycle.checked_sub(arm.start) != Some(u64::from(BOOST_HORIZON_CYCLES))
            || !(-1_000_000..=1_000_000).contains(&sample.utility_micros)
        {
            self.cancel("measurement-not-comparable");
        } else if arm.sample.is_some() {
            self.cancel("duplicate-measurement");
        } else {
            arm.sample = Some(sample);
            self.finish_pair();
        }
        true
    }

    fn finish_pair(&mut self) {
        let Some(trial) = self.open.as_ref() else {
            return;
        };
        let Some(second) = trial.second.as_ref() else {
            return;
        };
        if !trial.first.complete(trial.effects_clear) || !second.complete(trial.effects_clear) {
            return;
        }
        let (treatment, control) = if trial.first.assignment.withhold {
            (second, &trial.first)
        } else {
            (&trial.first, second)
        };
        let (Some(t), Some(c)) = (treatment.sample, control.sample) else {
            return;
        };
        let accepted = self.verifier.record(BenefitObservation {
            boot_epoch: self.epoch,
            sequence: trial.sequence,
            action_key: BOOST_TRIAL_KEY.into(),
            stratum_hash: (trial.context.stratum_hash
                ^ crate::engine::micro_canary::opaque_stratum_hash(&[
                    &trial.scope.action_key,
                    &trial.scope.pid.to_string(),
                    &trial.scope.start_sec.to_string(),
                    &trial.scope.start_usec.to_string(),
                ]))
            .max(1),
            policy_version: POLICY_VERSION,
            horizon_cycles: u64::from(BOOST_HORIZON_CYCLES),
            deadline_cycles: DEADLINE,
            treatment_start: treatment.start,
            treatment_end: t.resolved_cycle,
            control_start: control.start,
            control_end: c.resolved_cycle,
            treatment_utility_micros: t.utility_micros,
            control_utility_micros: c.utility_micros,
        });
        if accepted {
            self.counts.completed = self.counts.completed.saturating_add(1);
            self.open = None;
        } else {
            self.cancel("verifier-rejected-pair");
        }
    }

    pub fn status(&self) -> BoostTrialStatus {
        let mut out = self.counts.clone();
        out.enabled = self.enabled;
        if let Some(blocker) = self.verifier.blocker() {
            out.blocker = blocker.into();
        }
        out.state = if !self.enabled {
            "opt-in-required"
        } else if let Some(trial) = &self.open {
            let arm = trial.second.as_ref().unwrap_or(&trial.first);
            if arm.sample.is_none() {
                "measuring"
            } else if !arm.receipted {
                "waiting-receipt"
            } else if !arm.complete(trial.effects_clear) {
                "waiting-undo"
            } else {
                "waiting-complement"
            }
        } else if self.counts.blocker.is_empty() {
            "ready"
        } else {
            "blocked"
        }
        .into();
        out.verification = self.verifier.snapshot();
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::audit_types::DecisionReason;
    use crate::engine::decision_ledger::{CycleDecisionEvents, DecisionLedger, ReversionReason};
    use crate::engine::execute_actions::decision_event_for_root_action;
    use crate::engine::types::RootAction;

    #[test]
    fn evidence_recovery_boost_gate_uses_live_policy_not_lab_receipts() {
        let policy = PairGates::healthy_enabled();
        let environment = ExplorationGates::healthy();
        let world = Some(WorldIdentity {
            daemon_epoch: 1,
            revision: 1,
            ..WorldIdentity::default()
        });
        assert_eq!(admission_blocker(policy, environment, world, false), None);
        assert_eq!(
            admission_blocker(policy, environment, None, false),
            Some("world-unavailable")
        );
        assert_eq!(
            admission_blocker(policy, environment, world, true),
            Some("dry-run")
        );
        for unsafe_policy in [
            PairGates {
                experiments_enabled: false,
                ..policy
            },
            PairGates {
                continuity_safe: false,
                ..policy
            },
            PairGates {
                budget_available: false,
                ..policy
            },
            PairGates {
                profile_matches: false,
                ..policy
            },
            PairGates {
                inherited_safe: false,
                ..policy
            },
            PairGates {
                privacy_known: false,
                ..policy
            },
            PairGates {
                secure_input_known: false,
                ..policy
            },
            PairGates {
                secure_input: true,
                ..policy
            },
            PairGates {
                screen_capture: true,
                ..policy
            },
            PairGates {
                camera_active: true,
                ..policy
            },
            PairGates {
                sensitive_context: true,
                ..policy
            },
        ] {
            assert_eq!(
                admission_blocker(unsafe_policy, environment, world, false),
                unsafe_policy.status().blocker_label()
            );
            assert!(!unsafe_policy.allows_pair());
        }
        let unsafe_environment = ExplorationGates {
            memory_pressure: f64::NAN,
            ..environment
        };
        assert!(admission_blocker(policy, unsafe_environment, world, false).is_some());
    }

    #[test]
    fn evidence_recovery_boost_counts_only_verifier_accepted_pairs() {
        for verifier_rejects in [false, true] {
            let mut trial = BoostTrial::new(1);
            let mut ledger = DecisionLedger::new();
            let action = RootAction::BoostProcess {
                pid: 123,
                name: "Editor".into(),
                reason: "test".into(),
                decision_reason: DecisionReason::CausalInference,
                start_sec: 42,
                start_usec: 0,
            };
            let scope = BoostScope {
                pid: 123,
                start_sec: 42,
                start_usec: 0,
                action_key: crate::engine::telemetry_medallion::actuator_action_key(&action)
                    .unwrap(),
            };
            let context = TrialContext {
                world: WorldIdentity {
                    daemon_epoch: 1,
                    revision: 1,
                    ..WorldIdentity::default()
                },
                activity_hash: 1,
                stratum_hash: 1,
                healthy: true,
            };
            let control = BoostAssignment {
                correlation: 1,
                withhold: true,
            };
            let treatment = BoostAssignment {
                correlation: 2,
                withhold: false,
            };
            trial.open = Some(Trial {
                scope,
                context,
                sequence: 1,
                opened: 1,
                first: BoostTrial::arm(control, 1),
                second: None,
                effects_clear: true,
            });
            let effect = AppliedEffect::Nice { pid: 123, prior: 0 };
            let mut treatment_decision = None;
            for (assignment, start, outcome, effects) in [
                (control, 1, ActuatorDecisionOutcome::Blocked, vec![]),
                (
                    treatment,
                    10,
                    ActuatorDecisionOutcome::Applied,
                    vec![effect],
                ),
            ] {
                if !assignment.withhold {
                    trial.open.as_mut().unwrap().second = Some(BoostTrial::arm(assignment, start));
                }
                trial.dispatched(assignment.correlation, outcome, effects);
                let mut events = CycleDecisionEvents::default();
                let mut event = decision_event_for_root_action(&action, outcome, "fixture".into())
                    .with_correlation(assignment.correlation);
                event.set_cycle(start);
                assert!(events.push(event));
                let episodes = ledger.ingest_cycle_events(&mut events);
                assert_eq!(episodes.len(), 1);
                trial.observe_decisions(&episodes);
                assert!(trial.observe_sample(LabUtilitySample {
                    decision_id: assignment.correlation,
                    utility_micros: 1,
                    resolved_cycle: start + u64::from(BOOST_HORIZON_CYCLES),
                    confounded: false,
                    quality: 1.0,
                }));
                if !assignment.withhold {
                    treatment_decision = Some(episodes[0].id);
                }
            }
            assert_eq!(trial.status().completed, 0);
            if verifier_rejects {
                trial.verifier.invalidate("previous-window-censored");
            }
            trial.observe_restore(&ReconcileReceipt {
                effect,
                disposition: ReconcileDisposition::Reverted,
                parent_decision_id: treatment_decision,
                reason: ReversionReason::TtlExpired,
            });
            trial.maintain(14, context, true, 0);
            let status = trial.status();
            assert_eq!(status.completed, status.verification.accepted_pairs);
            assert_eq!(status.completed, u64::from(!verifier_rejects));
            assert_eq!(status.censored, u64::from(verifier_rejects));
            assert!(!status.verification.user_benefit_verified);
            assert!(!trial.is_open());
        }
    }

    #[test]
    fn restored_conflicted_matching_boost_receipt_cannot_complete_an_arm() {
        let mut trial = BoostTrial::new(1);
        let action = RootAction::BoostProcess {
            pid: 123,
            name: "Editor".into(),
            reason: "test".into(),
            decision_reason: DecisionReason::CausalInference,
            start_sec: 42,
            start_usec: 0,
        };
        let assignment = BoostAssignment {
            correlation: 42,
            withhold: false,
        };
        trial.open = Some(Trial {
            scope: BoostScope {
                pid: 123,
                start_sec: 42,
                start_usec: 0,
                action_key: crate::engine::telemetry_medallion::actuator_action_key(&action)
                    .unwrap(),
            },
            context: TrialContext {
                world: WorldIdentity {
                    daemon_epoch: 1,
                    revision: 1,
                    ..WorldIdentity::default()
                },
                activity_hash: 1,
                stratum_hash: 1,
                healthy: true,
            },
            sequence: 1,
            opened: 1,
            first: BoostTrial::arm(assignment, 1),
            second: None,
            effects_clear: true,
        });
        let mut ledger = DecisionLedger::new();
        let mut events = CycleDecisionEvents::default();
        let mut event = decision_event_for_root_action(
            &action,
            ActuatorDecisionOutcome::Applied,
            "fixture".into(),
        )
        .with_correlation(assignment.correlation);
        event.set_cycle(1);
        assert!(events.push(event));
        let mut episodes = ledger.ingest_cycle_events(&mut events);
        assert_eq!(episodes.len(), 1);
        episodes[0].envelope.empirical_conflict = true;
        trial.observe_decisions(&episodes);
        let status = trial.status();
        assert_eq!(status.completed, 0);
        assert_eq!(status.censored, 1);
        assert!(!trial.is_open());
    }
}

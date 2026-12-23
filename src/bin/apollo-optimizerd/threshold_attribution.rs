//! A counterfactual at the eligibility boundary cannot prove a host benefit.
//! Attribute the actual terminal when its exact decision is present; never
//! mutate the host, fabricate a control receipt or train global Q/Dyna here.
use apollo_engine::engine::{
    audit_types::DecisionReason,
    cognitive_contract::{CognitiveIdentity, UnifiedIntent},
    decision_ledger::{
        ActuatorDecisionEvent, ActuatorDecisionOutcome as Outcome, CycleDecisionEvents,
    },
    types::{RootAction, ThresholdCreditStatus},
};

const MAX_TARGETS: usize = 8;

pub struct Probe {
    pub identity: CognitiveIdentity,
    cycle: u64,
    step: u64,
    targets: Vec<UnifiedIntent>,
    candidates: u64,
    ambiguous: bool,
}

impl Probe {
    pub fn from_decision(
        identity: CognitiveIdentity,
        cycle: u64,
        step: u64,
        actions: &[RootAction],
    ) -> Self {
        let mut probe = Self {
            identity,
            cycle,
            step,
            targets: Vec::new(),
            candidates: 0,
            ambiguous: false,
        };
        for action in actions.iter().filter(|a| {
            matches!(
                a,
                RootAction::ThrottleProcess {
                    aggressive: false,
                    decision_reason: DecisionReason::PressureContext,
                    ..
                }
            )
        }) {
            probe.candidates = probe.candidates.saturating_add(1);
            let Ok(intent) = UnifiedIntent::from_root_action(action) else {
                probe.ambiguous = true;
                continue;
            };
            if probe.targets.len() >= MAX_TARGETS
                || probe
                    .targets
                    .iter()
                    .any(|u| u.same_materialized_actuator(&intent))
            {
                probe.ambiguous = true;
                continue;
            }
            probe.targets.push(intent);
        }
        probe
    }
}

#[derive(Default)]
pub struct Audit {
    stats: ThresholdCreditStatus,
    last_step: u64,
}

impl Audit {
    pub fn status(&self) -> ThresholdCreditStatus {
        self.stats
    }

    /// A late or ambiguous receipt cannot improve an earlier score.
    pub fn observe(&mut self, probe: &Probe, events: &CycleDecisionEvents, same_world: bool) {
        if probe.step <= self.last_step {
            return;
        }
        self.last_step = probe.step;
        let s = &mut self.stats;
        s.boundary_crossings = s.boundary_crossings.saturating_add(1);
        s.candidates = s.candidates.saturating_add(probe.candidates);
        if !same_world || probe.ambiguous || events.dropped_total() != 0 {
            s.unattributable = s.unattributable.saturating_add(probe.candidates);
            return;
        }
        for intent in &probe.targets {
            let mut matching = events.as_slice().iter().filter(|e| {
                e.proposal
                    .unified_intent
                    .as_ref()
                    .is_some_and(|u| u.same_materialized_actuator(intent))
                    || e.proposal
                        .cognitive_context
                        .as_ref()
                        .is_some_and(|c| c.intent.same_materialized_actuator(intent))
            });
            let Some(event) = matching.next() else {
                s.unresolved = s.unresolved.saturating_add(1);
                continue;
            };
            let Some(admitted) =
                exact_receipt(probe, intent, event).filter(|_| matching.next().is_none())
            else {
                s.unattributable = s.unattributable.saturating_add(1);
                continue;
            };
            s.admitted = s.admitted.saturating_add(u64::from(admitted));
            let counter = match event.outcome {
                Outcome::Applied => &mut s.applied,
                Outcome::NoOp => &mut s.no_op,
                Outcome::Failed => &mut s.failed,
                Outcome::Blocked | Outcome::Rejected | Outcome::Vetoed => &mut s.blocked,
                Outcome::Pending | Outcome::Expired | Outcome::Reverted => &mut s.unresolved,
            };
            *counter = counter.saturating_add(1);
        }
    }
}

fn exact_receipt(
    probe: &Probe,
    intent: &UnifiedIntent,
    event: &ActuatorDecisionEvent,
) -> Option<bool> {
    if event.observed_cycle != probe.cycle
        || event.proposal.proposed_cycle != probe.cycle
        || !event.attribution.grants_local_authority()
        || event.asynchronous_command
        || event.proposal.exploration.is_some()
        || event.proposal.canary_issuer.is_some()
        || event.proposal.lab_issuer.is_some()
    {
        return None;
    }
    let context = event.proposal.cognitive_context.as_ref()?;
    if context.identity != probe.identity
        || &context.intent != intent
        || context.admission_id().is_none()
    {
        return None;
    }
    let admitted = context.admission_reason() == "admitted";
    match event.outcome {
        Outcome::Applied | Outcome::NoOp | Outcome::Failed => {
            let terminal = match event.outcome {
                Outcome::Applied => "applied",
                Outcome::NoOp => "no-op",
                _ => "failed",
            };
            (admitted
                && context.materialization_id().is_some()
                && context.execution_id().is_some()
                && context.execution_result() == terminal)
                .then_some(true)
        }
        Outcome::Reverted => None,
        _ => context.execution_id().is_none().then_some(admitted),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use apollo_engine::engine::{
        cognitive_contract::{
            BoundedSupportSet, CognitiveDecisionContext, ExpectedOutcome, OutcomeDirection,
        },
        rsi::GenerationId,
        telemetry_medallion::ActuatorObjective,
        world_state::WorldIdentity,
    };

    fn identity() -> CognitiveIdentity {
        CognitiveIdentity::try_new(
            WorldIdentity {
                daemon_epoch: 1,
                revision: 3,
                capability_revision: 1,
                ..Default::default()
            },
            GenerationId(0),
        )
        .unwrap()
    }

    fn action(aggressive: bool) -> RootAction {
        RootAction::ThrottleProcess {
            pid: 7,
            name: "Worker".into(),
            aggressive,
            reason: "measured pressure".into(),
            decision_reason: DecisionReason::PressureContext,
            start_sec: 400,
            start_usec: 8,
        }
    }

    fn terminal(probe: &Probe, outcome: Outcome) -> ActuatorDecisionEvent {
        let mut context = CognitiveDecisionContext::try_new(
            probe.identity,
            probe.targets[0].clone(),
            BoundedSupportSet::new(),
            ExpectedOutcome {
                objective: ActuatorObjective::Responsiveness,
                direction: OutcomeDirection::Improve,
                horizon_cycles: 2,
            },
        )
        .unwrap();
        context.stamp_materialization(2, "materialized");
        context.stamp_admission(
            3,
            if outcome == Outcome::Blocked {
                "continuity"
            } else {
                "admitted"
            },
        );
        ActuatorDecisionEvent::local(
            "throttle:Worker",
            "Worker",
            probe.cycle,
            outcome,
            "native",
            "terminal",
        )
        .with_unified_intent(context.intent.clone())
        .with_cognitive_context(context)
    }

    #[test]
    fn one_step_one_receipt_and_noop_is_not_an_applied_effect() {
        let probe = Probe::from_decision(identity(), 9, 4, &[action(false), action(true)]);
        let mut e = CycleDecisionEvents::default();
        e.push(terminal(&probe, Outcome::NoOp));
        e.stamp_execution_lineage();
        let mut audit = Audit::default();
        audit.observe(&probe, &e, true);
        audit.observe(&probe, &e, true);
        let s = audit.status();
        assert_eq!(
            (
                s.boundary_crossings,
                s.candidates,
                s.admitted,
                s.no_op,
                s.applied
            ),
            (1, 1, 1, 1, 0)
        );
    }

    #[test]
    fn stale_foreign_overflowed_pending_and_duplicate_receipts_never_receive_execution_credit() {
        let probe = Probe::from_decision(identity(), 9, 4, &[action(false)]);
        for case in 0..6 {
            let mut event = terminal(&probe, Outcome::Applied);
            if case == 1 {
                event.observed_cycle += 1;
            }
            if case == 2 {
                event.attribution = Default::default();
            }
            if case == 3 {
                event.outcome = Outcome::Pending;
            }
            let mut events = CycleDecisionEvents::default();
            events.push(event.clone());
            if case == 4 {
                events.push(event);
            }
            if case == 5 {
                events.record_dropped(1);
            }
            events.stamp_execution_lineage();
            let mut audit = Audit::default();
            audit.observe(&probe, &events, case != 0);
            let s = audit.status();
            assert_eq!(s.applied, 0);
            assert_eq!(s.unattributable + s.unresolved, 1);
        }
    }

    #[test]
    fn successful_and_safety_blocked_terminals_stay_separate() {
        let mut audit = Audit::default();
        for (step, outcome) in [
            (1, Outcome::Applied),
            (2, Outcome::Blocked),
            (3, Outcome::Failed),
        ] {
            let probe = Probe::from_decision(identity(), 9 + step, step, &[action(false)]);
            let mut events = CycleDecisionEvents::default();
            events.push(terminal(&probe, outcome));
            events.stamp_execution_lineage();
            audit.observe(&probe, &events, true);
        }
        let s = audit.status();
        assert_eq!((s.admitted, s.applied, s.blocked, s.failed), (2, 1, 1, 1));
    }
}

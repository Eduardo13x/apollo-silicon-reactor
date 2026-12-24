//! Independent binary32 replay of the conservative cognitive planner's
//! selected Apply decision. This must not call the planner's utility,
//! routing, cost/risk, or certificate verification helpers.
use super::cognitive_contract::{CognitiveIdentity, UnifiedIntent};
use super::unified_cognitive_heads::{DecisionRoute, UnifiedDecision};

fn disruptive(intent: &UnifiedIntent) -> bool {
    match intent {
        UnifiedIntent::ProcessFreeze(_)
        | UnifiedIntent::KernelTuning(_)
        | UnifiedIntent::MemoryPolicy(_)
        | UnifiedIntent::Spotlight(_)
        | UnifiedIntent::Quarantine(_)
        | UnifiedIntent::NetworkPolicy(_)
        | UnifiedIntent::Coordinated(_) => true,
        UnifiedIntent::ProcessThrottle(throttle) => throttle.aggressive,
        UnifiedIntent::ProcessBoost(_)
        | UnifiedIntent::ProcessUnfreeze(_)
        | UnifiedIntent::ThreadQos(_)
        | UnifiedIntent::Prewarm(_)
        | UnifiedIntent::IoPolicy(_)
        | UnifiedIntent::EnergyPolicy(_) => false,
    }
}
/// V1 rule: bounded exact f32 under the compiling platform's IEEE-754
/// evaluation. FMA and alternate rounding modes are not in this contract.
pub(crate) fn verifies_apply(decision: &UnifiedDecision, identity: CognitiveIdentity) -> bool {
    if decision.proposal_id.identity != identity
        || decision.route != DecisionRoute::Apply
        || decision.withhold.is_some()
        || decision.floor_binding.is_some()
        || !(0.5_f32..=1.5).contains(&decision.prudence_kappa)
        || decision.uncertainty.get() >= 0.90
    {
        return false;
    }
    let p = decision.probability.get();
    let c = decision.confidence.get();
    let u = decision.uncertainty.get();
    let floor = if disruptive(&decision.intent) {
        0.75
    } else {
        0.60
    };
    if p < floor
        || c < floor
        || ![p, c, u, decision.prudence_kappa]
            .iter()
            .all(|v| v.is_finite())
    {
        return false;
    }
    let (cost, risk) = if matches!(decision.intent, UnifiedIntent::ProcessUnfreeze(_)) {
        (0.0_f32, 0.0_f32)
    } else if disruptive(&decision.intent) {
        (0.10_f32, 0.10_f32)
    } else {
        (0.02_f32, 0.02_f32)
    };
    let expected = (((p * c) - cost) - risk) - decision.prudence_kappa * u;
    expected.is_finite()
        && decision.expected_cost.to_bits() == cost.to_bits()
        && decision.expected_risk.to_bits() == risk.to_bits()
        && decision.conservative_utility_lcb.to_bits() == expected.to_bits()
        && (matches!(decision.intent, UnifiedIntent::ProcessUnfreeze(_)) || expected > 0.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::audit_types::DecisionReason;
    use crate::engine::cognitive_contract::{
        BoundedProbability, CognitiveIdentity, CognitiveProcessTarget, ExpectedOutcome,
        IntentRationale, OutcomeDirection, ProcessIntent, UnifiedIntent,
    };
    use crate::engine::cognitive_contract::{BoundedSupportSet, NominationSource, ProposalId};
    use crate::engine::rsi::GenerationId;
    use crate::engine::telemetry_medallion::ActuatorObjective;
    use crate::engine::unified_cognitive_heads::{DecisionRoute, UnifiedDecision};
    use crate::engine::world_state::WorldIdentity;

    fn fixture() -> UnifiedDecision {
        let identity = CognitiveIdentity {
            world: WorldIdentity {
                daemon_epoch: 2,
                revision: 3,
                workload_id: 4,
                capability_revision: 5,
                thermal_revision: 6,
                process_revision: 7,
                session_revision: 8,
                kill_switch: false,
                sleeping: false,
            },
            generation: GenerationId(9),
        };
        let target = CognitiveProcessTarget::try_new(10, "test".into(), 11, 12).unwrap();
        let intent = UnifiedIntent::ProcessBoost(ProcessIntent {
            target,
            rationale: IntentRationale {
                reason: "test".into(),
                decision_reason: DecisionReason::PressureContext,
            },
        });
        let p = BoundedProbability::try_new(0.9).unwrap();
        let c = BoundedProbability::try_new(0.8).unwrap();
        let u = BoundedProbability::try_new(0.1).unwrap();
        let k = 1.0_f32;
        let expected = (((p.get() * c.get()) - 0.02_f32) - 0.02_f32) - k * u.get();
        UnifiedDecision {
            proposal_id: ProposalId {
                identity,
                sequence: 1,
            },
            intent,
            source: NominationSource::NativeTargeting,
            expected: ExpectedOutcome {
                objective: ActuatorObjective::Responsiveness,
                direction: OutcomeDirection::Improve,
                horizon_cycles: 3,
            },
            support: BoundedSupportSet::new(),
            probability: p,
            producer_probability: p,
            confidence: c,
            producer_confidence: c,
            uncertainty: u,
            conservative_utility_lcb: expected,
            prudence_kappa: k,
            expected_cost: 0.02,
            expected_risk: 0.02,
            route: DecisionRoute::Apply,
            withhold: None,
            floor_binding: None,
        }
    }
    #[test]
    fn independently_recomputes_f32_utility_and_refuses_rehashed_one_bit_forgeries() {
        let mut d = fixture();
        let identity = d.proposal_id.identity;
        assert!(verifies_apply(&d, identity));
        d.conservative_utility_lcb = f32::from_bits(d.conservative_utility_lcb.to_bits() + 1);
        assert!(!verifies_apply(&d, identity));
        d = fixture();
        d.expected_risk += 0.001;
        assert!(!verifies_apply(&d, identity));
        d = fixture();
        d.confidence = BoundedProbability::try_new(0.59).unwrap();
        assert!(!verifies_apply(&d, identity));
        d = fixture();
        d.prudence_kappa = f32::NAN;
        assert!(!verifies_apply(&d, identity));
    }
}

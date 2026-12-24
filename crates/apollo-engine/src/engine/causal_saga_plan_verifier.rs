//! Independent terminal conservation verifier for the bounded cognitive plan.
//! Replays input-to-terminal indexing without calling planner code.
use super::cognitive_contract::{ActionNomination, ProposalId};
use super::unified_cognitive_heads::{PlanningTerminalReason, UnifiedPlan, MAX_ACTION_NOMINATIONS};

pub(crate) fn verifies(nominations: &[ActionNomination], plan: &UnifiedPlan) -> bool {
    let retained = nominations.len().min(MAX_ACTION_NOMINATIONS);
    let excess = nominations.len().saturating_sub(retained);
    if plan.terminal_records.len() != retained
        || plan.decisions.len() > retained
        || plan.recommendations.len() > retained
        || plan.abstentions.len() > retained
    {
        return false;
    }
    match (plan.terminal_overflow.as_ref(), excess) {
        (None, 0) => {}
        (Some(range), n) if n > 0 => {
            if range.identity != plan.identity
                || range.first_sequence as usize != retained
                || range.count as usize != n
                || !matches!(
                    range.reason,
                    PlanningTerminalReason::InputCapacity | PlanningTerminalReason::DecisiveVeto
                )
            {
                return false;
            }
        }
        _ => return false,
    }
    // A forged transcript cannot omit, reorder, duplicate, or substitute
    // terminals, even if the attacker recomputes every commitment hash.
    for (i, (nomination, terminal)) in nominations.iter().zip(&plan.terminal_records).enumerate() {
        if terminal.proposal_id != ProposalId::new(plan.identity, i as u32)
            || terminal.source != nomination.source
            || (terminal.reason == PlanningTerminalReason::StaleIdentity
                && nomination.identity.is_current_for(plan.identity))
        {
            return false;
        }
    }
    let mut seen = vec![false; retained];
    for decision in &plan.decisions {
        if decision.route != super::unified_cognitive_heads::DecisionRoute::Apply
            || !record_decision(nominations, plan, decision, &mut seen)
            || plan
                .terminal_records
                .get(decision.proposal_id.sequence as usize)
                .is_none_or(|terminal| terminal.reason != PlanningTerminalReason::Apply)
        {
            return false;
        }
    }
    for decision in &plan.recommendations {
        if decision.route != super::unified_cognitive_heads::DecisionRoute::Recommend
            || !record_decision(nominations, plan, decision, &mut seen)
            || plan
                .terminal_records
                .get(decision.proposal_id.sequence as usize)
                .is_none_or(|terminal| terminal.reason == PlanningTerminalReason::Apply)
        {
            return false;
        }
    }
    for abstention in &plan.abstentions {
        let index = abstention.proposal_id.sequence as usize;
        if index >= retained || seen[index] {
            return false;
        }
        seen[index] = true;
        if plan.terminal_records.get(index).is_none_or(|t| {
            t.proposal_id != abstention.proposal_id
                || t.source != abstention.source
                || abstention.proposal_id != ProposalId::new(plan.identity, index as u32)
                || nominations.get(index).is_none_or(|original| {
                    original.intent != abstention.intent || original.source != abstention.source
                })
        }) {
            return false;
        }
    }
    plan.decisions.len()
        <= super::unified_cognitive_heads::MAX_DISRUPTIVE_ACTIONS_PER_CYCLE
            + super::unified_cognitive_heads::MAX_SOFT_ACTIONS_PER_CYCLE
        && plan.recommendations.len()
            <= super::unified_cognitive_heads::MAX_RECOMMENDATIONS_PER_CYCLE
        && plan.abstentions.len() <= super::unified_cognitive_heads::MAX_ABSTENTIONS_PER_CYCLE
}

fn record_decision(
    nominations: &[ActionNomination],
    plan: &UnifiedPlan,
    decision: &super::unified_cognitive_heads::UnifiedDecision,
    seen: &mut [bool],
) -> bool {
    let i = decision.proposal_id.sequence as usize;
    if i >= seen.len() || seen[i] {
        return false;
    }
    seen[i] = true;
    let (Some(original), Some(terminal)) = (nominations.get(i), plan.terminal_records.get(i))
    else {
        return false;
    };
    decision.proposal_id == ProposalId::new(plan.identity, i as u32)
        && decision.source == original.source
        && decision.intent == original.intent
        && decision.expected == original.expected
        && terminal.source == decision.source
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::{
        cognitive_contract::{BoundedSupportSet, CognitiveIdentity},
        rsi::GenerationId,
        unified_cognitive_heads::{ApplyFloorGap, PlanAbstentionReason, PlanOutcome},
        world_state::WorldIdentity,
    };
    #[test]
    fn original_terminal_conservation_rejects_forged_overflow() {
        let id = CognitiveIdentity {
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
            generation: GenerationId(0),
        };
        let mut plan = UnifiedPlan {
            identity: id,
            terminal_records: Vec::new(),
            terminal_overflow: None,
            decisions: Vec::new(),
            recommendations: Vec::new(),
            abstentions: Vec::new(),
            support: BoundedSupportSet::new(),
            rejections: Vec::new(),
            outcome: PlanOutcome::Abstained(PlanAbstentionReason::NoCandidate),
            stale_targets: 0,
            decisive_vetoed: 0,
            nomination_capacity_dropped: 0,
            budget_withheld: 0,
            duplicates_dropped: 0,
            candidate_capacity_dropped: 0,
            abstentions_dropped: 0,
            floor_gap: ApplyFloorGap::default(),
        };
        assert!(verifies(&[], &plan));
        plan.terminal_overflow = Some(
            super::super::unified_cognitive_heads::PlanningTerminalRange {
                identity: id,
                first_sequence: 0,
                count: 1,
                reason: PlanningTerminalReason::InputCapacity,
            },
        );
        assert!(!verifies(&[], &plan));
    }
}

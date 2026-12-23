//! Architecture invariants: CognitiveCore is the unique producer of adaptive
//! intent. Teachers cannot execute. Executors cannot invent targets.
//! Governance stays outside the Core. Targeting lives inside the Core.

use apollo_engine::engine::audit_types::DecisionReason;
use apollo_engine::engine::cognitive_model::{
    AdaptivePerception, ApolloAction, CognitiveCore, Decision, ProcessObservation, SharedZ,
    TeacherEvidence, UnavailableReason, COGNITIVE_CONTRACT,
};
use apollo_engine::engine::rsi::GenerationId;
use apollo_engine::engine::types::{InteractiveContext, RootAction};

fn perception_boost(pid: u32, name: &str) -> AdaptivePerception {
    let mut perception = AdaptivePerception::empty();
    perception.processes.push(ProcessObservation {
        pid,
        name: name.into(),
        interactive: true,
        acceleration_permitted: true,
        start_sec: 1,
        ..ProcessObservation::default()
    });
    perception
}

fn perception_throttle(pid: u32, name: &str) -> AdaptivePerception {
    let mut perception = AdaptivePerception::empty();
    perception.processes.push(ProcessObservation {
        pid,
        name: name.into(),
        background_noise: true,
        can_hard_throttle: true,
        ipc: 0.1,
        start_sec: 1,
        ..ProcessObservation::default()
    });
    perception
}

fn perception_freeze(pid: u32, name: &str) -> AdaptivePerception {
    let mut perception = AdaptivePerception::empty();
    perception.context = InteractiveContext::BackgroundPressure;
    perception.effective_context = InteractiveContext::BackgroundPressure;
    perception.memory_pressure = 0.95;
    perception.extreme_pressure = 0.78;
    perception.swap_delta_bps = 5.0 * 1024.0 * 1024.0;
    perception.processes.push(ProcessObservation {
        pid,
        name: name.into(),
        cpu: 1.0,
        rss: 400 * 1024 * 1024,
        can_freeze: true,
        start_sec: 1,
        ..ProcessObservation::default()
    });
    perception
}

fn frame_from(
    perception: AdaptivePerception,
    teachers: TeacherEvidence,
) -> apollo_engine::engine::cognitive_model::ApolloDecisionFrame {
    CognitiveCore::decide(GenerationId(0), &SharedZ::empty(), &teachers, &perception)
}

#[test]
fn prewarm_does_not_execute_without_core_proposed() {
    let teachers = TeacherEvidence::none();
    let frame = frame_from(AdaptivePerception::empty(), teachers);
    assert!(!frame.actions.prewarm.is_proposed());
    assert!(matches!(
        frame.actions.prewarm,
        Decision::Unavailable(UnavailableReason::NoCandidate)
    ));
}

#[test]
fn interaction_qos_does_not_execute_without_core_proposed() {
    let frame = frame_from(AdaptivePerception::empty(), TeacherEvidence::none());
    assert!(!frame.actions.interaction_qos.is_proposed());
    assert!(!frame
        .proposed_actions()
        .contains(&ApolloAction::InteractionQoS));
}

#[test]
fn boost_throttle_freeze_come_from_core_targets_not_foreign_root_actions() {
    let mut perception = perception_boost(11, "Editor");
    let throttle = perception_throttle(22, "Helper");
    let freeze = perception_freeze(33, "Idle");
    perception.processes.extend(throttle.processes);
    perception.context = freeze.context;
    perception.effective_context = freeze.effective_context;
    perception.memory_pressure = freeze.memory_pressure;
    perception.extreme_pressure = freeze.extreme_pressure;
    perception.swap_delta_bps = freeze.swap_delta_bps;
    perception.processes.extend(freeze.processes);
    let frame = frame_from(perception, TeacherEvidence::none());
    let actions = CognitiveCore::materialize(&frame);
    assert!(actions
        .iter()
        .any(|a| matches!(a, RootAction::BoostProcess { pid: 11, .. })));
    assert!(actions
        .iter()
        .any(|a| matches!(a, RootAction::ThrottleProcess { pid: 22, .. })));
    assert!(actions
        .iter()
        .any(|a| matches!(a, RootAction::FreezeProcess { pid: 33, .. })));
}

#[test]
fn unavailable_produces_zero_matching_adaptive_action() {
    let frame = frame_from(AdaptivePerception::empty(), TeacherEvidence::none());
    assert!(CognitiveCore::materialize(&frame).is_empty());
    assert_eq!(frame.proposed_actions(), vec![ApolloAction::NoOp]);
}

#[test]
fn teacher_can_supply_evidence_but_not_execute() {
    let mut teachers = TeacherEvidence::none();
    teachers.prewarm = true;
    teachers.prewarm_app = Some("Preview".into());
    teachers.prewarm_pid = Some(8);
    teachers.markov_confidence = Some(0.72);
    teachers.qos = true;
    teachers.qos_pid = Some(7);
    let frame = frame_from(AdaptivePerception::empty(), teachers);
    assert!(frame.actions.prewarm.is_proposed());
    assert!(frame.actions.interaction_qos.is_proposed());
    let adaptive = CognitiveCore::materialize(&frame);
    assert!(
        adaptive.is_empty(),
        "QoS/prewarm are not RootActions; teachers must not materialize Boost/Throttle/Freeze"
    );
}

#[test]
fn teacher_prewarm_is_proposed_without_gold_confidence() {
    let mut teachers = TeacherEvidence::none();
    teachers.prewarm = true;
    teachers.prewarm_app = Some("Preview".into());
    teachers.prewarm_pid = Some(8);
    let frame = frame_from(AdaptivePerception::empty(), teachers.clone());
    assert!(frame.actions.prewarm.is_proposed());
    teachers.markov_confidence = Some(0.10);
    let low = frame_from(AdaptivePerception::empty(), teachers);
    assert!(low.actions.prewarm.is_proposed());
}

#[test]
fn commit_then_filter_keeps_late_teacher_throttle() {
    let mut frame = frame_from(AdaptivePerception::empty(), TeacherEvidence::none());
    let late = RootAction::ThrottleProcess {
        pid: 41,
        name: "Helper".into(),
        aggressive: false,
        reason: "coordinated-cluster".into(),
        decision_reason: DecisionReason::PressureContext,
        start_sec: 0,
        start_usec: 0,
    };
    assert!(CognitiveCore::filter_to_frame(&frame, vec![late.clone()]).is_empty());
    CognitiveCore::commit_teacher_targets(&mut frame, std::slice::from_ref(&late));
    let kept = CognitiveCore::filter_to_frame(&frame, vec![late]);
    assert_eq!(kept.len(), 1);
    assert!(matches!(
        kept[0],
        RootAction::ThrottleProcess { pid: 41, .. }
    ));
}

#[test]
fn distill_prior_is_advisory_not_a_family_wide_throttle_veto() {
    let mut teachers = TeacherEvidence::none();
    teachers.distill_throttle = Some(0.25);
    let frame = frame_from(perception_throttle(41, "Helper"), teachers);

    assert!(
        frame.actions.throttle.is_proposed(),
        "three confounded family samples must not veto every concrete throttle target"
    );
    assert!(CognitiveCore::materialize(&frame)
        .iter()
        .any(|action| matches!(action, RootAction::ThrottleProcess { pid: 41, .. })));
}

#[test]
fn frame_filter_rejects_same_pid_throttle_with_mutated_intensity() {
    let mut frame = frame_from(AdaptivePerception::empty(), TeacherEvidence::none());
    let nominated = RootAction::ThrottleProcess {
        pid: 41,
        name: "Helper".into(),
        aggressive: false,
        reason: "coordinated-cluster".into(),
        decision_reason: DecisionReason::PressureContext,
        start_sec: 12,
        start_usec: 34,
    };
    CognitiveCore::commit_teacher_targets(&mut frame, std::slice::from_ref(&nominated));

    let mut forged = nominated;
    if let RootAction::ThrottleProcess { aggressive, .. } = &mut forged {
        *aggressive = true;
    }
    assert!(
        CognitiveCore::filter_to_frame(&frame, vec![forged]).is_empty(),
        "the executor cannot escalate a nominated soft throttle"
    );
}

#[test]
fn executor_cannot_invent_or_retarget_core_decision() {
    let frame = frame_from(perception_boost(11, "Editor"), TeacherEvidence::none());
    let forged = vec![
        RootAction::BoostProcess {
            pid: 99,
            name: "Editor".into(),
            reason: "downstream".into(),
            decision_reason: DecisionReason::PressureContext,
            start_sec: 0,
            start_usec: 0,
        },
        RootAction::ThrottleProcess {
            pid: 11,
            name: "Editor".into(),
            aggressive: true,
            reason: "invented throttle".into(),
            decision_reason: DecisionReason::PressureContext,
            start_sec: 0,
            start_usec: 0,
        },
        RootAction::FreezeProcess {
            pid: 11,
            name: "Editor".into(),
            reason: "invented freeze".into(),
            decision_reason: DecisionReason::PressureContext,
            start_sec: 0,
            start_usec: 0,
        },
    ];
    let kept = CognitiveCore::filter_to_frame(&frame, forged);
    assert!(
        kept.is_empty(),
        "an executor cannot add or retarget adaptive actions"
    );
    let from_core = CognitiveCore::materialize(&frame);
    assert_eq!(from_core.len(), 1);
    assert!(matches!(
        from_core[0],
        RootAction::BoostProcess { pid: 11, .. }
    ));
}

#[test]
fn survival_safety_thermal_remain_outside_the_action_space() {
    let src = include_str!("../src/engine/cognitive_model.rs");
    let production = src.split("#[cfg(test)]").next().unwrap();
    let start = production.find("pub enum ApolloAction").unwrap();
    let enum_src = &production[start..production.find("pub struct ActionHeads").unwrap()];
    assert!(!enum_src.contains("Survival"));
    assert!(!enum_src.contains("Safety"));
    assert!(!enum_src.contains("KillSwitch"));
    assert!(!enum_src.contains("Mutation"));
    assert!(!enum_src.contains("Thermal"));
}

#[test]
fn no_proposal_bypasses_frame_filter() {
    let frame = frame_from(AdaptivePerception::empty(), TeacherEvidence::none());
    let sneaky = vec![RootAction::BoostProcess {
        pid: 1,
        name: "Editor".into(),
        reason: "bypass".into(),
        decision_reason: DecisionReason::PressureContext,
        start_sec: 0,
        start_usec: 0,
    }];
    assert!(CognitiveCore::filter_to_frame(&frame, sneaky).is_empty());
}

#[test]
fn kill_switch_and_mutation_authority_are_not_in_the_core() {
    let production = include_str!("../src/engine/cognitive_model.rs")
        .split("#[cfg(test)]")
        .next()
        .unwrap();
    assert!(!production.contains("MutationAuthority"));
    assert!(!production.contains("apollo.disable"));
    assert!(!production.contains("kill_switch"));
    assert_eq!(COGNITIVE_CONTRACT, 8);
}

#[test]
fn mutation_authority_is_not_callable_from_the_core() {
    let production = include_str!("../src/engine/cognitive_model.rs")
        .split("#[cfg(test)]")
        .next()
        .unwrap();
    assert!(!production.contains("EvidencePromotion"));
    assert!(!production.contains("promote("));
}

#[test]
fn adversarial_downstream_without_frame_is_rejected() {
    let empty = apollo_engine::engine::cognitive_model::ApolloDecisionFrame::empty(GenerationId(0));
    let injected = vec![
        RootAction::BoostProcess {
            pid: 7,
            name: "injected".into(),
            reason: "no-frame".into(),
            decision_reason: DecisionReason::PressureContext,
            start_sec: 0,
            start_usec: 0,
        },
        RootAction::set_sysctl(
            "kern.maxfiles",
            "1024",
            "mechanical",
            DecisionReason::PressureContext,
        ),
    ];
    let kept = CognitiveCore::filter_to_frame(&empty, injected);
    assert_eq!(kept.len(), 1);
    assert!(matches!(kept[0], RootAction::SetSysctl(_)));
}

#[test]
fn no_dual_brain_flags_in_the_core() {
    let production = include_str!("../src/engine/cognitive_model.rs")
        .split("#[cfg(test)]")
        .next()
        .unwrap();
    for banned in [
        "core_enabled",
        "use_core",
        "fallback_legacy",
        "unused: bool",
        "pub fn authorize(",
        "from_legacy",
    ] {
        assert!(!production.contains(banned), "{banned}");
    }
}

#[test]
fn targeting_lives_in_the_core_not_decide_actions() {
    let decide = include_str!("../src/engine/decide_actions.rs")
        .split("#[cfg(test)]")
        .next()
        .unwrap();
    assert!(
        !decide.contains("intent.boosts.push"),
        "PID ranking must not live in decide_actions"
    );
    assert!(!decide.contains("intent.throttles.push"));
    assert!(!decide.contains("intent.freezes.push"));
    assert!(!decide.contains("intent.thread_qos.push"));
    assert!(decide.contains("AdaptivePerception"));
    let targeting = include_str!("../src/engine/cognitive_targeting.rs")
        .split("#[cfg(test)]")
        .next()
        .unwrap();
    assert!(targeting.contains("pub fn rank("));
    let core = include_str!("../src/engine/cognitive_model.rs")
        .split("#[cfg(test)]")
        .next()
        .unwrap();
    assert!(core.contains("let ranked = rank_with_veto("));
    assert!(!decide.contains("rank_with_veto("));
}

#[test]
fn agent_and_skills_do_not_construct_adaptive_root_actions() {
    let agent = include_str!("../../../src/bin/apollo-optimizerd/daemon_agent_actions.rs");
    let production_agent = agent.split("#[cfg(test)]").next().unwrap();
    assert!(
        !production_agent.contains("RootAction::throttle("),
        "Agent must nominate, not construct throttle RootAction"
    );
    let skills = include_str!("../../../src/bin/apollo-optimizerd/daemon_skill_tick.rs");
    let production_skills = skills.split("#[cfg(test)]").next().unwrap();
    assert!(
        !production_skills.contains("RootAction::throttle("),
        "Skills must nominate, not construct throttle RootAction"
    );
}

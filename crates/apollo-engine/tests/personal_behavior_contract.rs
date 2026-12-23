use apollo_engine::engine::personal_behavior::{
    AdviceBasis, BehaviorCorrection, BehaviorError, BehaviorExample, BehaviorModel, CorrectionKind,
    ExampleOrigin, Feedback, WorkContext, WorkStrategy, WorkTask, MAX_BEHAVIOR_EVENTS,
    MAX_BEHAVIOR_SOURCES,
};

fn example(
    id: u64,
    source: &str,
    sequence: u64,
    strategy: WorkStrategy,
    feedback: Feedback,
) -> BehaviorExample {
    BehaviorExample {
        event_id: id,
        source_id: source.into(),
        source_revision: 1,
        source_sequence: sequence,
        task: WorkTask::Debug,
        context: WorkContext::Ambiguous,
        strategy,
        origin: ExampleOrigin::UserDemonstration,
        feedback,
    }
}

fn grant(model: &mut BehaviorModel, source: &str) {
    model.authorize_source(source, 1, true, true).unwrap();
}

fn advice(model: &BehaviorModel) -> apollo_engine::engine::personal_behavior::BehaviorAdvice {
    model.advise(WorkTask::Debug, WorkContext::Ambiguous)
}

#[test]
fn b01_learning_requires_explicit_source_scope() {
    let mut model = BehaviorModel::default();
    assert_eq!(
        model.learn(example(
            1,
            "demo",
            1,
            WorkStrategy::Explore,
            Feedback::Helpful
        )),
        Err(BehaviorError::ScopeDenied)
    );
    model.authorize_source("demo", 1, false, true).unwrap();
    assert_eq!(
        model.learn(example(
            1,
            "demo",
            1,
            WorkStrategy::Explore,
            Feedback::Helpful
        )),
        Err(BehaviorError::ScopeDenied)
    );
    assert_eq!(model.event_count(), 0);
}

#[test]
fn b02_recommend_scope_is_independent_from_learning() {
    let mut model = BehaviorModel::default();
    model.authorize_source("manual", 1, true, false).unwrap();
    model
        .learn(example(
            1,
            "manual",
            1,
            WorkStrategy::Explore,
            Feedback::Helpful,
        ))
        .unwrap();
    assert!(advice(&model).insufficient_evidence);
    model.authorize_source("manual", 1, true, true).unwrap();
    assert_eq!(
        advice(&model).imitation.unwrap().strategy,
        WorkStrategy::Explore
    );
    model.suspend_all();
    assert!(advice(&model).insufficient_evidence);
}

#[test]
fn b02_revoke_one_source_suspends_only_its_live_authority() {
    let mut model = BehaviorModel::default();
    grant(&mut model, "one");
    grant(&mut model, "two");
    model
        .learn(example(
            1,
            "one",
            1,
            WorkStrategy::Explore,
            Feedback::Helpful,
        ))
        .unwrap();
    model
        .learn(example(2, "two", 1, WorkStrategy::Test, Feedback::Helpful))
        .unwrap();
    assert_eq!(model.live_grants(), 2);
    assert!(model.revoke_source("one"));
    assert!(!model.revoke_source("one"));
    assert_eq!(model.live_grants(), 1);
    assert_eq!(
        advice(&model).imitation.unwrap().strategy,
        WorkStrategy::Test
    );
    assert_eq!(model.event_count(), 2);
}

#[test]
fn b03_idempotence_sequence_and_source_revision() {
    let mut model = BehaviorModel::default();
    grant(&mut model, "manual");
    let sample = example(2, "manual", 1, WorkStrategy::Explore, Feedback::Unknown);
    model.learn(sample.clone()).unwrap();
    assert_eq!(model.learn(sample), Err(BehaviorError::ReplayedEvent));
    assert_eq!(
        model.learn(example(
            3,
            "manual",
            1,
            WorkStrategy::Test,
            Feedback::Unknown
        )),
        Err(BehaviorError::ReplayedEvent)
    );
    assert_eq!(
        model.learn(example(
            2,
            "manual",
            2,
            WorkStrategy::Test,
            Feedback::Unknown
        )),
        Err(BehaviorError::ReplayedEvent)
    );
    assert_eq!(
        model.authorize_source("manual", 2, true, true),
        Err(BehaviorError::SourceRevisionMismatch)
    );
    let mut wrong_revision = example(4, "manual", 2, WorkStrategy::Test, Feedback::Unknown);
    wrong_revision.source_revision = 2;
    assert_eq!(
        model.learn(wrong_revision),
        Err(BehaviorError::SourceRevisionMismatch)
    );
    assert_eq!(model.event_count(), 1);
}

#[test]
fn b04_imitation_and_improvement_hypothesis_are_distinct() {
    let mut model = BehaviorModel::default();
    grant(&mut model, "manual");
    model
        .learn(example(
            1,
            "manual",
            1,
            WorkStrategy::Explore,
            Feedback::Unhelpful,
        ))
        .unwrap();
    model
        .learn(example(
            2,
            "manual",
            2,
            WorkStrategy::Explore,
            Feedback::Unknown,
        ))
        .unwrap();
    model
        .learn(example(
            3,
            "manual",
            3,
            WorkStrategy::Explore,
            Feedback::Unknown,
        ))
        .unwrap();
    model
        .learn(example(
            4,
            "manual",
            4,
            WorkStrategy::Test,
            Feedback::Helpful,
        ))
        .unwrap();
    model
        .learn(example(
            5,
            "manual",
            5,
            WorkStrategy::Test,
            Feedback::Helpful,
        ))
        .unwrap();
    let result = advice(&model);
    assert_eq!(result.imitation.unwrap().strategy, WorkStrategy::Explore);
    let candidate = result.experiment.unwrap();
    assert_eq!(candidate.strategy, WorkStrategy::Test);
    assert_eq!(candidate.favorable_feedback, 2);
    assert!(candidate.hypothesis_only);
    assert_eq!(candidate.evidence_ids, vec![5, 4]);
}

#[test]
fn b05_explicit_correction_overrides_and_can_be_cleared() {
    let mut model = BehaviorModel::default();
    grant(&mut model, "manual");
    model
        .learn(example(
            1,
            "manual",
            1,
            WorkStrategy::Explore,
            Feedback::Unknown,
        ))
        .unwrap();
    model
        .learn(example(
            2,
            "manual",
            2,
            WorkStrategy::Explore,
            Feedback::Unknown,
        ))
        .unwrap();
    let correction = BehaviorCorrection {
        source_id: "manual".into(),
        source_revision: 1,
        task: WorkTask::Debug,
        context: WorkContext::Ambiguous,
        strategy: WorkStrategy::Outline,
        kind: CorrectionKind::Prefer,
    };
    model.correct(correction.clone()).unwrap();
    assert_eq!(
        advice(&model).imitation.unwrap().basis,
        AdviceBasis::ExplicitPreference
    );
    assert_eq!(
        advice(&model).imitation.unwrap().strategy,
        WorkStrategy::Outline
    );
    model
        .correct(BehaviorCorrection {
            kind: CorrectionKind::Avoid,
            ..correction
        })
        .unwrap();
    assert_eq!(
        advice(&model).imitation.unwrap().strategy,
        WorkStrategy::Explore
    );
    assert!(model
        .clear_correction(
            "manual",
            1,
            WorkTask::Debug,
            WorkContext::Ambiguous,
            WorkStrategy::Outline,
        )
        .unwrap());
    assert_eq!(
        advice(&model).imitation.unwrap().strategy,
        WorkStrategy::Explore
    );
}

#[test]
fn b06_forget_source_removes_influence_without_erasing_other_sources() {
    let mut model = BehaviorModel::default();
    grant(&mut model, "a");
    grant(&mut model, "b");
    model
        .learn(example(1, "a", 1, WorkStrategy::Explore, Feedback::Helpful))
        .unwrap();
    model
        .learn(example(2, "b", 1, WorkStrategy::Test, Feedback::Helpful))
        .unwrap();
    model
        .correct(BehaviorCorrection {
            source_id: "a".into(),
            source_revision: 1,
            task: WorkTask::Debug,
            context: WorkContext::Ambiguous,
            strategy: WorkStrategy::Explore,
            kind: CorrectionKind::Prefer,
        })
        .unwrap();
    assert_eq!(
        advice(&model).imitation.unwrap().strategy,
        WorkStrategy::Explore
    );
    assert!(model.forget_source("a"));
    assert_eq!(model.event_count(), 1);
    assert_eq!(
        advice(&model).imitation.unwrap().strategy,
        WorkStrategy::Test
    );
    assert!(!model.forget_source("a"));
}

#[test]
fn b07_forget_all_erases_habits_and_authority() {
    let mut model = BehaviorModel::default();
    grant(&mut model, "manual");
    model
        .learn(example(
            1,
            "manual",
            1,
            WorkStrategy::Explore,
            Feedback::Helpful,
        ))
        .unwrap();
    model.forget_all();
    assert_eq!(model.event_count(), 0);
    assert!(advice(&model).insufficient_evidence);
    assert_eq!(
        model.learn(example(
            2,
            "manual",
            2,
            WorkStrategy::Explore,
            Feedback::Helpful
        )),
        Err(BehaviorError::ScopeDenied)
    );
}

#[test]
fn b08_restore_cannot_import_grants_or_corrupt_state() {
    let mut model = BehaviorModel::default();
    grant(&mut model, "manual");
    model
        .learn(example(
            1,
            "manual",
            1,
            WorkStrategy::Explore,
            Feedback::Helpful,
        ))
        .unwrap();
    let serialized = model.to_json().unwrap();
    assert!(!serialized.contains("runtime_grants"));
    let mut loaded = BehaviorModel::from_json(&serialized).unwrap();
    assert_eq!(loaded.event_count(), 1);
    assert!(advice(&loaded).insufficient_evidence);
    loaded.authorize_source("manual", 1, false, true).unwrap();
    assert_eq!(
        advice(&loaded).imitation.unwrap().strategy,
        WorkStrategy::Explore
    );

    let mut value: serde_json::Value = serde_json::from_str(&serialized).unwrap();
    value["schema_version"] = serde_json::json!(99);
    assert_eq!(
        BehaviorModel::from_json(&value.to_string()),
        Err(BehaviorError::UnsupportedSchema)
    );
    let mut value: serde_json::Value = serde_json::from_str(&serialized).unwrap();
    let duplicated_event = value["events"][0].clone();
    value["events"]
        .as_array_mut()
        .unwrap()
        .push(duplicated_event);
    assert_eq!(
        BehaviorModel::from_json(&value.to_string()),
        Err(BehaviorError::InvalidState)
    );
    let mut value: serde_json::Value = serde_json::from_str(&serialized).unwrap();
    value["runtime_grants"] = serde_json::json!({"manual": {"learn": true}});
    assert_eq!(
        BehaviorModel::from_json(&value.to_string()),
        Err(BehaviorError::InvalidState)
    );
}

#[test]
fn b09_caps_and_context_scoping() {
    let mut model = BehaviorModel::default();
    grant(&mut model, "manual");
    for id in 1..=(MAX_BEHAVIOR_EVENTS as u64) {
        model
            .learn(example(
                id,
                "manual",
                id,
                WorkStrategy::Explore,
                Feedback::Unknown,
            ))
            .unwrap();
    }
    assert_eq!(
        model.learn(example(
            MAX_BEHAVIOR_EVENTS as u64 + 1,
            "manual",
            MAX_BEHAVIOR_EVENTS as u64 + 1,
            WorkStrategy::Explore,
            Feedback::Unknown
        )),
        Err(BehaviorError::CapacityExceeded)
    );
    assert_eq!(model.event_count(), MAX_BEHAVIOR_EVENTS);
    assert_eq!(advice(&model).imitation.unwrap().evidence_ids.len(), 8);
    assert!(
        model
            .advise(WorkTask::Research, WorkContext::Ambiguous)
            .insufficient_evidence
    );
    assert!(
        model
            .advise(WorkTask::Debug, WorkContext::Normal)
            .insufficient_evidence
    );
    for index in 1..MAX_BEHAVIOR_SOURCES {
        model
            .authorize_source(&format!("s{index}"), 1, true, true)
            .unwrap();
    }
    assert_eq!(
        model.authorize_source("one-too-many", 1, true, true),
        Err(BehaviorError::CapacityExceeded)
    );
}

#[test]
fn b10_typed_schema_cannot_hold_raw_instructions_or_another_uid() {
    let mut model = BehaviorModel::default();
    assert_eq!(
        model.authorize_source("../user/private", 1, true, true),
        Err(BehaviorError::InvalidSource)
    );
    assert_eq!(
        model.authorize_source(&"x".repeat(65), 1, true, true),
        Err(BehaviorError::InvalidSource)
    );
    let injected = r#"{"event_id":1,"source_id":"manual","source_revision":1,"source_sequence":1,"task":"debug","context":"ambiguous","strategy":"execute-shell","origin":"user-demonstration","feedback":"helpful"}"#;
    assert!(serde_json::from_str::<BehaviorExample>(injected).is_err());
    assert_eq!(model.event_count(), 0);
}

#[test]
fn b11_apollo_initiated_actions_do_not_become_imitation_or_positive_effect_claims() {
    let mut model = BehaviorModel::default();
    grant(&mut model, "manual");
    let mut sample = example(1, "manual", 1, WorkStrategy::Explore, Feedback::Helpful);
    sample.origin = ExampleOrigin::ApolloSuggested;
    model.learn(sample).unwrap();
    assert!(advice(&model).insufficient_evidence);
    assert!(advice(&model).experiment.is_none());
}

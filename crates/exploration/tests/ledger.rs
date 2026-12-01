use home_exploration::{
    Budget, Evidence, IntentSpec, IntentState, Outcome, Store, TaskSpec, TaskStatus,
};
use serde_json::json;

fn intent(name: &str, depends_on: Vec<String>) -> IntentSpec {
    IntentSpec {
        instruction: name.into(),
        kind: "fixture".into(),
        depends_on,
        assets: Vec::new(),
        token_limit: 100,
    }
}
fn create(store: &Store) -> String {
    store
        .create(TaskSpec {
            user: "alice".into(),
            goal: "Verify local fixture".into(),
            budget: Budget {
                tokens: 500,
                turns: 3,
                workers: 2,
            },
            assets: Vec::new(),
        })
        .unwrap()
        .id
}
fn outcome() -> Outcome {
    Outcome {
        success: true,
        summary: "The fixture returned actual evidence".into(),
        tokens: 40,
        evidence: vec![Evidence::observation("response", json!({"status":200})).unwrap()],
    }
}

#[test]
fn dependencies_and_leases_prevent_double_completion_and_keep_charged_attempts() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::open(directory.path().join("graph.redb")).unwrap();
    let task = create(&store);
    let first = store
        .add_intent("alice", &task, intent("First", Vec::new()))
        .unwrap();
    store
        .add_intent("alice", &task, intent("Second", vec![first.id]))
        .unwrap();
    let stale = store
        .claim_ready("alice", &task, 1000, 100)
        .unwrap()
        .unwrap();
    assert!(store
        .claim_ready("alice", &task, 1050, 100)
        .unwrap()
        .is_none());
    let retry = store
        .claim_ready("alice", &task, 1100, 100)
        .unwrap()
        .unwrap();
    assert!(store.complete(&stale, outcome(), 1101).is_err());
    store.complete(&retry, outcome(), 1101).unwrap();
    let next = store
        .claim_ready("alice", &task, 1102, 100)
        .unwrap()
        .unwrap();
    store.complete(&next, outcome(), 1103).unwrap();
    let completed = store.finish("alice", &task).unwrap();
    assert!(matches!(completed.status, TaskStatus::Completed));
    assert_eq!(completed.spent_turns, 3);
    assert_eq!(completed.spent_tokens, 180);
    assert!(store.complete(&retry, outcome(), 1104).is_err());
}

#[test]
fn concurrent_claims_are_bounded_and_graphs_remain_private() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::open(directory.path().join("graph.redb")).unwrap();
    let private = store
        .asset("alice", "room", "kitchen", json!({"occupied":true}))
        .unwrap();
    assert!(store
        .create(TaskSpec {
            user: "bob".into(),
            goal: "Use another user's asset".into(),
            budget: Budget::default(),
            assets: vec![private.id]
        })
        .is_err());
    let task = create(&store);
    for _ in 0..3 {
        store
            .add_intent("alice", &task, intent("Concurrent", Vec::new()))
            .unwrap();
    }
    std::thread::scope(|scope| {
        let handles: Vec<_> = (0..6)
            .map(|_| scope.spawn(|| store.claim_ready("alice", &task, 1000, 1000).unwrap()))
            .collect();
        assert_eq!(
            handles
                .into_iter()
                .filter_map(|handle| handle.join().unwrap())
                .count(),
            2
        );
    });
    assert!(store.snapshot("bob", &task).is_err());
    assert!(store.tasks("bob").unwrap().is_empty());
    assert_eq!(
        store
            .snapshot("alice", &task)
            .unwrap()
            .intents
            .iter()
            .filter(|intent| matches!(intent.state, IntentState::Claimed { .. }))
            .count(),
        2
    );
}

#[test]
fn changed_artifacts_and_forged_lessons_are_rejected() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::open(directory.path().join("graph.redb")).unwrap();
    let task = create(&store);
    store
        .add_intent("alice", &task, intent("Report", Vec::new()))
        .unwrap();
    let claim = store
        .claim_ready("alice", &task, 1000, 1000)
        .unwrap()
        .unwrap();
    let report = directory.path().join("report.json");
    std::fs::write(&report, b"original report").unwrap();
    let evidence = Evidence::artifact("eval_report", &report).unwrap();
    std::fs::write(&report, b"changed report").unwrap();
    assert!(store
        .complete(
            &claim,
            Outcome {
                success: true,
                summary: "Claims success".into(),
                tokens: 40,
                evidence: vec![evidence]
            },
            1001
        )
        .is_err());
    assert!(store
        .propose_lesson(
            "alice",
            &task,
            "fixture cue",
            "do a check",
            vec!["invented".into()]
        )
        .is_err());
    let observed = outcome();
    let evidence_id = observed.evidence[0].id.clone();
    store.complete(&claim, observed, 1001).unwrap();
    store.finish("alice", &task).unwrap();
    let lesson = store
        .propose_lesson(
            "alice",
            &task,
            "fixture cue",
            "do a check",
            vec![evidence_id],
        )
        .unwrap();
    assert_eq!(lesson.status, "candidate");
    assert_eq!(
        store.shadow_lessons("alice", "fixture", 2).unwrap().len(),
        1
    );
    assert!(store
        .shadow_lessons("bob", "fixture", 2)
        .unwrap()
        .is_empty());
    assert!(store
        .shadow_lessons("alice", "fixture", 0)
        .unwrap()
        .is_empty());
}

#[test]
fn artifact_import_is_idempotent_and_scoped_by_user_and_kind() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::open(directory.path().join("graph.redb")).unwrap();
    let report = directory.path().join("evaluation.json");
    std::fs::write(&report, b"{\"passed\":false,\"score\":9}").unwrap();
    let first = store
        .record_artifact("alice", "evaluation", &report)
        .unwrap();
    assert_eq!(
        store
            .record_artifact("alice", "evaluation", &report)
            .unwrap(),
        first
    );
    assert_ne!(
        store.record_artifact("alice", "training", &report).unwrap(),
        first
    );
    assert_ne!(
        store.record_artifact("bob", "evaluation", &report).unwrap(),
        first
    );
    let snapshot = store.snapshot("alice", &first).unwrap();
    assert_eq!(snapshot.intents[0].spec.kind, "evaluation");
    assert_eq!(snapshot.evidence[0].kind, "evaluation");
    assert_eq!(snapshot.evidence[0].data["size"], 26);
    assert_eq!(store.tasks("alice").unwrap().len(), 2);
    assert!(store.snapshot("bob", &first).is_err());
}

//! M1 through the production composition. Only the model connection is scripted.
use super::*;
use crate::llm::providers::{mock::MockStreamEvent as Mock, wire::check_encoders};
use miumiu_core::{
    decide::{Submission, WhenBusy},
    entry::{Author, Entry, Outcome, Part},
    session::{ReceiptId, Seq, SessionId},
};

pub(super) async fn turn(kernel: &Kernel, id: SessionId, after: Seq, question: &str) -> Seq {
    let input = Submission {
        receipt: ReceiptId(Uuid::now_v7()),
        author: Author::Owner,
        parts: vec![Part::Text(question.into())],
        reply_to: None,
        self_contained: false,
        when_busy: WhenBusy::Reject,
        budget: Default::default(),
    };
    kernel.submit(id, input).await.unwrap();
    let mut watch = kernel.watch(id, Some(after));
    timeout(Duration::from_secs(15), async {
        loop {
            for record in watch.next().await.unwrap().records {
                if let Entry::TurnEnd { outcome, .. } = record.entry {
                    assert_eq!(outcome, Outcome::Completed);
                    return record.seq;
                }
            }
        }
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn m1_frozen_card_and_file_results_survive_edits_and_reopen_on_both_wires() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = config();
    cfg["memory"] = json!({"distill":{"enabled":false}});
    let paths = fixture(&dir, cfg);
    let read = |call| Mock::tool_call(call, "read", json!({"path":"note.txt"}));
    let model = MockModel::from_stream_turns([
        vec![Mock::text("Checking."), read("call_first")],
        vec![Mock::text("First answer.")],
        vec![Mock::text("Second answer.")],
        vec![read("call_again")],
        vec![Mock::text("Third answer.")],
    ]);
    let app = start(&paths, &model).await;
    let note = app.workspace().join("note.txt");
    fs::write(&note, "first file contents").unwrap();
    let fact = app
        .kernel()
        .remember(
            Uuid::now_v7(),
            FactClass::Personal,
            Scope::Global,
            "原始偏好".into(),
        )
        .await
        .unwrap();
    let open = app.prepare_session(Default::default()).await.unwrap();
    let id = app.kernel().open(open).await.unwrap();
    let first = turn(app.kernel(), id, 0, "Read the note.").await;
    app.kernel()
        .revise(
            Uuid::now_v7(),
            fact.id,
            Some(1),
            "updated preference".into(),
        )
        .await
        .unwrap();
    fs::write(&note, "updated file contents").unwrap();
    let second = turn(app.kernel(), id, first, "What did it say?").await;
    app.shutdown().await.unwrap();

    let app = start(&paths, &model).await;
    turn(app.kernel(), id, second, "再读一次。").await;
    let records = app.kernel().watch(id, None).next().await.unwrap().records;
    let deltas: Vec<_> = records
        .iter()
        .filter_map(|r| match &r.entry {
            Entry::Context {
                kind: miumiu_core::entry::ContextKind::MemoryDelta,
                text,
            } => {
                assert_eq!(r.turn, 2);
                Some(
                    miumiu_core::alignment::MemoryDelta::decode(text)
                        .unwrap()
                        .text(),
                )
            }
            _ => None,
        })
        .collect();
    assert_eq!(deltas.len(), 1);
    assert!(deltas[0].contains("updated preference"));
    let next = app.prepare_session(Default::default()).await.unwrap();
    let original = app.kernel().head(id).await.unwrap().head;
    let warm = app.kernel().fork(id, None).await.unwrap();
    let cold = app.kernel().fork_with(id, None, next).await.unwrap();
    let warm = app.kernel().head(warm).await.unwrap().head;
    let cold = app.kernel().head(cold).await.unwrap().head;
    assert_eq!(warm.owner_card, original.owner_card);
    assert_eq!(warm.basis, original.basis);
    assert_eq!(cold.card_facts, [fact.id].into());
    assert!(cold.basis > warm.basis);
    assert!(cold.owner_card.is_some() && cold.owner_card != warm.owner_card);
    app.shutdown().await.unwrap();

    let requests = model.requests();
    assert_eq!(requests.len(), 5);
    for (index, request) in requests.iter().enumerate() {
        assert_eq!(request.system, requests[0].system);
        assert_eq!(
            request
                .messages
                .iter()
                .filter(|m| m.text_estimate() == deltas[0])
                .count(),
            usize::from(index >= 2)
        );
    }
    assert_eq!(requests[0].history_len, 0);
    assert_eq!(requests[1].history_len, 0);
    assert!(requests[2].history_len > 0);
    assert!(requests[3].history_len > requests[2].history_len);
    assert_eq!(requests[4].history_len, requests[3].history_len);
    for (step, question) in [
        (0, "Read the note."),
        (2, "What did it say?"),
        (3, "再读一次。"),
    ] {
        let request = &requests[step];
        assert_eq!(
            request.messages[request.history_len].text_estimate(),
            question
        );
    }
    for (step, contents) in [(1, "first file contents"), (4, "updated file contents")] {
        let result = requests[step].messages.last().unwrap().text_estimate();
        assert!(result.contains(contents), "{result}");
    }
    for request in &requests {
        let system = request.system.as_deref().unwrap();
        assert!(system.contains("Write short answers."));
        assert!(system.contains("原始偏好") && !system.contains("updated preference"));
        assert_eq!(request.model, "fixture");
        assert!(request.tools.iter().any(|tool| tool.name == "read"));
        assert!(request.cache_scope.is_some());
    }
    check_encoders(&requests);
}

#[tokio::test]
async fn a_second_provider_sees_only_eligible_facts_and_cannot_bypass_framing() {
    use miumiu_core::alignment::{
        AlignmentProvider, CardChange, CardFact, CardScope, CARD_HEADER, MAX_OWNER_CARD_BYTES,
    };
    struct Alternative;
    impl AlignmentProvider for Alternative {
        fn card(&self, facts: &[CardFact], scope: &CardScope) -> Vec<String> {
            assert_eq!(scope.project, None);
            assert_eq!(facts.len(), 1);
            vec![
                format!("custom   {}", facts[0].statement),
                "界".repeat(MAX_OWNER_CARD_BYTES),
            ]
        }

        fn delta(&self, _: &[CardChange]) -> Vec<String> {
            vec!["custom change".into()]
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let paths = fixture(&dir, config());
    let model = MockModel::from_stream_turns([
        vec![Mock::tool_call(
            "delegate",
            "delegate",
            json!({"task":"check"}),
        )],
        vec![Mock::text("child result")],
        vec![Mock::text("done")],
    ]);
    let script = model.clone();
    let connect: ConnectModel = Arc::new(move |_, _| Ok(Arc::new(script.clone())));
    let app = Composition::start_with_alignment(
        &paths,
        [(ProviderId::OpenAi, connect)],
        Arc::new(Alternative),
        |_, _| {},
    )
    .await
    .unwrap();
    let kernel = app.kernel();
    let open = app.prepare_session(Default::default()).await.unwrap();
    let instructions = open.system.clone();
    for (class, scope, text) in [
        (FactClass::Personal, Scope::Global, "private"),
        (FactClass::Knowledge, Scope::Global, "knowledge"),
        (
            FactClass::Project,
            Scope::Project("other".into()),
            "project",
        ),
    ] {
        kernel
            .remember(Uuid::now_v7(), class, scope, text.into())
            .await
            .unwrap();
    }
    let id = kernel.open(open).await.unwrap();
    kernel
        .remember(
            Uuid::now_v7(),
            FactClass::Feedback,
            Scope::Global,
            "new".into(),
        )
        .await
        .unwrap();
    turn(kernel, id, 0, "check").await;
    let requests = model.requests();
    assert_eq!(requests.len(), 3);
    let system = requests[0].system.as_deref().unwrap();
    assert!(system.ends_with(&format!("{CARD_HEADER}\ncustom private")));
    assert_eq!(requests[0].system, requests[2].system);
    let child = requests[1].system.as_deref().unwrap();
    assert_eq!(child, instructions);
    assert_eq!(
        requests[0].messages.last().unwrap().text_estimate(),
        format!("{CARD_HEADER}\ncustom change")
    );
    assert!(requests[1]
        .messages
        .iter()
        .all(|m| !m.text_estimate().contains("custom change")));
    assert!(requests[1]
        .tools
        .iter()
        .all(|t| !matches!(t.name.as_str(), "recall" | "zoom" | "remember")));
    app.shutdown().await.unwrap();
}

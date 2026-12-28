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
        .remember(Uuid::now_v7(), FactClass::Personal, Scope::Global, "原始偏好".into())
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
    let next = app.prepare_session(Default::default()).await.unwrap();
    let next_card = next.owner_card.unwrap();
    assert!(next_card.contains("updated preference") && !next_card.contains("原始偏好"));
    app.shutdown().await.unwrap();

    let requests = model.requests();
    assert_eq!(requests.len(), 5);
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

use super::*;
use crate::llm::providers::mock::MockStreamEvent as Mock;
use miumiu_core::{
    entry::{ContextKind, Outcome, ToolResult},
    permission::RuntimeMode,
};
use serde_json::json;
use tokio::time::{timeout, Duration};

pub(super) async fn approval(inbox: &mut Inbox) -> (GateId, mmdb::store::GateProjection) {
    timeout(Duration::from_secs(10), async {
        loop {
            for (gate, row) in inbox.next().await.unwrap().gates {
                if row.gate.answer.is_none() {
                    return (gate, row);
                }
            }
        }
    })
    .await
    .expect("no approval")
}

pub(super) fn required(cwd: &Path) -> OpenSession {
    let mut open = chat(cwd);
    open.mode.runtime = RuntimeMode::ApprovalRequired;
    open
}

#[tokio::test]
async fn first_valid_verdict_wins_and_only_the_granted_subject_survives_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store");
    let echo = Arc::new(Echo::default());
    let ask = |text| vec![Mock::tool_call("x", "echo", json!({"text":text}))];
    let model = MockModel::from_stream_turns([
        ask("once"),
        ask("once"),
        vec![Mock::text("done")],
        ask("once"),
        ask("different"),
        vec![Mock::text("done")],
        ask("cancel"),
    ]);
    let kernel = Kernel::start(
        mmdb::Store::create(&path).unwrap(),
        Drivers {
            tools: echo.clone(),
            ..drivers(dir.path(), model.clone())
        },
    )
    .unwrap();
    let id = kernel.open(required(dir.path())).await.unwrap();
    let mut inbox = kernel.inbox(None);
    assert!(inbox.next().await.unwrap().gates.is_empty());
    let mut sub = input("go", WhenBusy::Reject);
    sub.budget.calls = Some(3);
    kernel.submit(id, sub).await.unwrap();
    let (gate, row) = approval(&mut inbox).await;
    assert_eq!(row.session, id);
    assert!(echo.calls.lock().unwrap().is_empty());
    assert!(matches!(
        kernel.answer(gate, 0, Answer::Accept).await,
        Err(Error::Rejected(Rejection::StaleGate))
    ));
    assert!(matches!(
        kernel.answer(gate, 1, Answer::Text("wrong".into())).await,
        Err(Error::Rejected(Rejection::InvalidAnswer))
    ));
    let (a, b) = tokio::join!(
        kernel.answer(gate, 1, Answer::Accept),
        kernel.answer(gate, 1, Answer::Accept)
    );
    assert!(matches!(
        (a, b),
        (Ok(()), Err(Error::Rejected(Rejection::StaleGate)))
            | (Err(Error::Rejected(Rejection::StaleGate)), Ok(()))
    ));
    let (second, _) = approval(&mut inbox).await;
    assert_ne!(second, gate);
    kernel
        .answer(second, 1, Answer::AcceptForSession)
        .await
        .unwrap();
    let records = through_turn(&mut kernel.watch(id, None), 1).await;
    assert_eq!(
        records
            .iter()
            .filter(|r| matches!(
                r.entry,
                Entry::Context {
                    kind: ContextKind::BudgetNotice,
                    ..
                }
            ))
            .count(),
        1
    );
    assert_eq!(echo.calls.lock().unwrap().as_slice(), ["once", "once"]);
    assert!(model
        .requests()
        .iter()
        .all(|req| req.system.as_deref() == Some("Test instructions")));
    let kernel = kernel.reopen(path).await.unwrap();
    let mut inbox = kernel.inbox(None);
    kernel
        .submit(id, input("more", WhenBusy::Reject))
        .await
        .unwrap();
    let (third, _) = approval(&mut inbox).await;
    assert_eq!(echo.calls.lock().unwrap().len(), 3);
    kernel.answer(third, 1, Answer::Decline).await.unwrap();
    let records = through_turn(&mut kernel.watch(id, None), 2).await;
    assert!(records.iter().any(|r| matches!(
        r.entry,
        Entry::Outcome {
            attempt: 0,
            result: ToolResult::Err(_),
            ..
        }
    )));
    kernel
        .submit(id, input("more", WhenBusy::Reject))
        .await
        .unwrap();
    let (fourth, _) = approval(&mut inbox).await;
    kernel.answer(fourth, 1, Answer::Cancel).await.unwrap();
    let records = through_turn(&mut kernel.watch(id, None), 3).await;
    assert!(matches!(
        records.last().unwrap().entry,
        Entry::TurnEnd {
            outcome: Outcome::Cancelled,
            ..
        }
    ));
    assert_eq!(echo.calls.lock().unwrap().len(), 3);
    assert_eq!(model.request_count(), 7);
    kernel.shutdown().await.unwrap();
}

#[tokio::test]
async fn reopening_an_unanswered_approval_closes_it_without_dispatch() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store");
    let model =
        MockModel::from_stream_turns([vec![Mock::tool_call("x", "echo", json!({"text":"never"}))]]);
    let echo = Arc::new(Echo::default());
    let kernel = Kernel::start(
        mmdb::Store::create(&path).unwrap(),
        Drivers {
            tools: echo.clone(),
            ..drivers(dir.path(), model)
        },
    )
    .unwrap();
    let id = kernel.open(required(dir.path())).await.unwrap();
    kernel
        .submit(id, input("go", WhenBusy::Reject))
        .await
        .unwrap();
    let (gate, row) = approval(&mut kernel.inbox(None)).await;
    let kernel = kernel.reopen(path).await.unwrap();
    let page = kernel.inbox(Some(row.cursor)).next().await.unwrap();
    assert_eq!(page.gates[0].1.gate.answer, Some(Answer::Interrupted));
    assert!(kernel.answer(gate, 1, Answer::Accept).await.is_err());
    assert!(echo.calls.lock().unwrap().is_empty());
    assert!(matches!(
        kernel
            .watch(id, None)
            .next()
            .await
            .unwrap()
            .records
            .last()
            .unwrap()
            .entry,
        Entry::TurnEnd {
            outcome: Outcome::Interrupted,
            ..
        }
    ));
    kernel.shutdown().await.unwrap();
}

#[tokio::test]
async fn stopping_or_timing_out_a_live_write_waits_for_physical_settlement() {
    for deadline in [None, Some(1500)] {
        let dir = tempfile::tempdir().unwrap();
        let model = MockModel::from_stream_turns([vec![Mock::tool_call(
            "x",
            "echo",
            json!({"text":"drain"}),
        )]]);
        let echo = Arc::new(Echo::default());
        let kernel = Kernel::start(
            mmdb::Store::create(dir.path().join("store")).unwrap(),
            Drivers {
                tools: echo.clone(),
                ..drivers(dir.path(), model.clone())
            },
        )
        .unwrap();
        let id = kernel.open(chat(dir.path())).await.unwrap();
        let mut sub = input("go", WhenBusy::Reject);
        sub.budget.deadline_ms = deadline;
        kernel.submit(id, sub).await.unwrap();
        timeout(Duration::from_secs(5), echo.entered.notified())
            .await
            .unwrap();
        if deadline.is_none() {
            kernel.stop(id).await.unwrap();
        }
        timeout(Duration::from_secs(5), echo.cancelled.notified())
            .await
            .unwrap();
        let count = |db: &mmdb::ReadView| Ok(db.claims().count());
        assert_eq!(kernel.reader.read(count).await.unwrap(), 1);
        echo.release.notify_one();
        let records = through_turn(&mut kernel.watch(id, None), 1).await;
        assert!(matches!(
            records.last().unwrap().entry,
            Entry::TurnEnd {
                outcome: Outcome::Cancelled,
                ..
            }
        ));
        assert_eq!(kernel.reader.read(count).await.unwrap(), 0);
        assert_eq!(model.request_count(), 1);
        kernel.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn an_absent_effect_requires_fresh_authority_even_after_a_grant_and_restart() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store");
    let echo = Arc::new(Echo::default());
    let uncertain = || Mock::tool_call("u", "echo", json!({"text":"uncertain"}));
    let model = MockModel::from_stream_turns([
        vec![
            uncertain(),
            Mock::tool_call("later", "echo", json!({"text":"never"})),
        ],
        vec![uncertain()],
        vec![Mock::text("declined")],
    ]);
    let kernel = Kernel::start(
        mmdb::Store::create(&path).unwrap(),
        Drivers {
            tools: echo.clone(),
            ..drivers(dir.path(), model.clone())
        },
    )
    .unwrap();
    let id = kernel.open(required(dir.path())).await.unwrap();
    kernel
        .submit(id, input("go", WhenBusy::Reject))
        .await
        .unwrap();
    let (gate, _) = approval(&mut kernel.inbox(None)).await;
    kernel
        .answer(gate, 1, Answer::AcceptForSession)
        .await
        .unwrap();
    let records = through_turn(&mut kernel.watch(id, None), 1).await;
    assert!(matches!(
        records.last().unwrap().entry,
        Entry::TurnEnd {
            outcome: Outcome::Interrupted,
            ..
        }
    ));
    assert!(records.iter().any(|r| matches!(
        r.entry,
        Entry::Outcome {
            attempt: 0,
            result: ToolResult::Interrupted,
            ..
        }
    )));
    let (review, _) = approval(&mut kernel.inbox(None)).await;
    kernel
        .resolve(review, "no effect found".into(), Resolution::Absent)
        .await
        .unwrap();
    let kernel = kernel.reopen(path).await.unwrap();
    assert_eq!(model.request_count(), 1);
    kernel
        .submit(id, input("again", WhenBusy::Reject))
        .await
        .unwrap();
    let (retry, row) = approval(&mut kernel.inbox(None)).await;
    assert!(matches!(
        row.gate.ask,
        miumiu_core::entry::Ask::Approval { .. }
    ));
    kernel.answer(retry, 1, Answer::Decline).await.unwrap();
    through_turn(&mut kernel.watch(id, None), 2).await;
    assert_eq!(echo.calls.lock().unwrap().as_slice(), ["uncertain"]);
    kernel.shutdown().await.unwrap();
}

#[tokio::test]
async fn absent_requires_an_explicit_verdict_for_a_reworded_write_after_reopen() {
    use miumiu_core::{entry::Ask, tool::ApprovalClass};
    for mode in [RuntimeMode::FullAccess, RuntimeMode::AutoAcceptEdits] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store");
        let echo = Arc::new(Echo {
            effect: ToolEffectContract::non_idempotent_write()
                .with_approval(ApprovalClass::WorkspaceEdit),
            ..Default::default()
        });
        let model = MockModel::from_stream_turns([
            vec![children::echo("uncertain")],
            vec![children::echo("reworded")],
            vec![Mock::text("done")],
            vec![children::echo("reworded")],
            vec![children::echo("another")],
            vec![Mock::text("declined")],
        ]);
        let kernel = Kernel::start(
            mmdb::Store::create(&path).unwrap(),
            Drivers {
                tools: echo.clone(),
                ..drivers(dir.path(), model)
            },
        )
        .unwrap();
        let mut open = chat(dir.path());
        open.mode.runtime = mode;
        let id = kernel.open(open).await.unwrap();
        kernel
            .submit(id, input("go", WhenBusy::Reject))
            .await
            .unwrap();
        through_turn(&mut kernel.watch(id, None), 1).await;
        let (review, _) = approval(&mut kernel.inbox(None)).await;
        kernel
            .resolve(review, "verified absent".into(), Resolution::Absent)
            .await
            .unwrap();
        let kernel = kernel.reopen(path).await.unwrap();
        kernel
            .submit(id, input("again", WhenBusy::Reject))
            .await
            .unwrap();
        let (retry, row) = approval(&mut kernel.inbox(None)).await;
        assert!(matches!(row.gate.ask, Ask::Approval { .. }));
        assert_eq!(echo.calls.lock().unwrap().as_slice(), ["uncertain"]);
        kernel
            .answer(retry, 1, Answer::AcceptForSession)
            .await
            .unwrap();
        through_turn(&mut kernel.watch(id, None), 2).await;
        kernel
            .submit(id, input("more", WhenBusy::Reject))
            .await
            .unwrap();
        let (changed, row) = approval(&mut kernel.inbox(None)).await;
        assert!(
            matches!(row.gate.ask, Ask::Approval { description, .. } if description.contains("another"))
        );
        kernel.answer(changed, 1, Answer::Decline).await.unwrap();
        through_turn(&mut kernel.watch(id, None), 3).await;
        assert_eq!(
            echo.calls.lock().unwrap().as_slice(),
            ["uncertain", "reworded", "reworded"]
        );
        kernel.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn changing_mode_keeps_frozen_tools_but_restricts_live_dispatch_and_forks() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("store");
    let model = MockModel::from_stream_turns([
        vec![Mock::text("first")],
        vec![Mock::tool_call("x", "echo", json!({"text":"blocked"}))],
        vec![Mock::text("refused")],
        vec![Mock::tool_call("y", "echo", json!({"text":"ask"}))],
        vec![Mock::text("ok")],
    ]);
    let echo = Arc::new(Echo::default());
    let kernel = Kernel::start(
        mmdb::Store::create(&root).unwrap(),
        Drivers {
            tools: echo.clone(),
            ..drivers(dir.path(), model.clone())
        },
    )
    .unwrap();
    let id = kernel.open(chat(dir.path())).await.unwrap();
    kernel
        .submit(id, input("hello", WhenBusy::Reject))
        .await
        .unwrap();
    let at = through_turn(&mut kernel.watch(id, None), 1)
        .await
        .last()
        .unwrap()
        .seq;
    let mut mode = required(dir.path()).mode;
    mode.interaction = miumiu_core::permission::InteractionMode::Plan;
    mode.requested = Some(mode.runtime);
    kernel.change_mode(id, ask_mode(mode)).await.unwrap();
    let page = kernel.watch(id, Some(at)).next().await.unwrap();
    assert!(matches!(
        page.records.as_slice(),
        [Record {
            entry: Entry::Context {
                kind: ContextKind::ModeChanged,
                ..
            },
            ..
        }]
    ));
    let kernel = kernel.reopen(root).await.unwrap();
    assert_eq!(kernel.head(id).await.unwrap().mode, mode);
    let branch = kernel.fork(id, page.through).await.unwrap();
    assert_eq!(kernel.head(branch).await.unwrap().mode, mode);
    let prior = kernel.fork(id, at).await.unwrap();
    assert_eq!(
        kernel.head(prior).await.unwrap().mode,
        EffectiveMode::default()
    );
    kernel
        .submit(id, input("write", WhenBusy::Reject))
        .await
        .unwrap();
    let rows = through_turn(&mut kernel.watch(id, Some(page.through)), 2).await;
    assert!(!rows.iter().any(|r| matches!(r.entry, Entry::Intent(_))));
    assert!(echo.calls.lock().unwrap().is_empty());
    let requests = model.requests();
    assert_eq!(requests[0].system, requests[1].system);
    assert_eq!(requests[0].tools, requests[1].tools);
    assert_eq!(
        requests[0].messages,
        requests[1].messages[..requests[0].messages.len()]
    );
    assert!(requests[1]
        .messages
        .iter()
        .any(|m| m.text_estimate().contains("plan")));
    kernel
        .change_mode(id, ask_mode(required(dir.path()).mode))
        .await
        .unwrap();
    kernel
        .submit(id, input("ask", WhenBusy::Reject))
        .await
        .unwrap();
    let (gate, row) = approval(&mut kernel.inbox(None)).await;
    assert!(matches!(
        kernel.change_mode(id, ask_mode(EffectiveMode::default())).await,
        Err(Error::Rejected(Rejection::Busy))
    ));
    kernel
        .answer(gate, row.gate.revision, Answer::Accept)
        .await
        .unwrap();
    through_turn(&mut kernel.watch(id, None), 3).await;
    assert_eq!(echo.calls.lock().unwrap().as_slice(), ["ask"]);
    kernel.shutdown().await.unwrap();
}

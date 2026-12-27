use super::*;
use crate::llm::providers::mock::MockStreamEvent as Mock;
use miumiu_core::{
    decide::ReceiptStatus,
    entry::{Outcome, ToolResult},
};
use serde_json::json;
use tokio::time::{timeout, Duration};

#[tokio::test]
async fn a_blocked_tool_allows_queue_replay_reject_withdraw_and_ordered_steers() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store");
    let echo = Arc::new(Echo::read());
    let model = MockModel::from_stream_turns([
        vec![
            Mock::tool_call("a", "echo", json!({"text":"block"})),
            Mock::tool_call("b", "echo", json!({"text":"second"})),
            Mock::final_response_with_total_tokens(8),
        ],
        vec![
            Mock::text("answer"),
            Mock::final_response_with_total_tokens(12),
        ],
        vec![Mock::text("queued answer")],
    ]);
    let kernel = Kernel::start(
        mmdb::Store::create(&path).unwrap(),
        Drivers {
            tools: echo.clone(),
            ..drivers(dir.path(), model.clone())
        },
    )
    .unwrap();
    let id = kernel.open(chat(dir.path())).await.unwrap();
    let first = input("initial", WhenBusy::Reject);
    let (a, b) = tokio::join!(
        kernel.submit(id, first.clone()),
        kernel.submit(id, first.clone())
    );
    let receipt = a.unwrap();
    assert_eq!(receipt.status, ReceiptStatus::Accepted(1));
    assert_eq!(b.unwrap(), receipt);
    timeout(Duration::from_secs(5), echo.entered.notified())
        .await
        .unwrap();
    let page = kernel.watch(id, None).next().await.unwrap();
    assert!(matches!(
        page.records.last().unwrap().entry,
        Entry::Intent(_)
    ));
    assert_eq!(model.request_count(), 1);
    let mut conflict = first.clone();
    conflict.parts = vec![Part::Text("other".into())];
    assert!(matches!(
        kernel.submit(id, conflict).await,
        Err(Error::Rejected(Rejection::Conflict))
    ));
    assert!(matches!(
        kernel.submit(id, input("busy", WhenBusy::Reject)).await,
        Err(Error::Rejected(Rejection::Busy))
    ));
    let withdraw = input("withdraw", WhenBusy::Queue);
    let followup = input("followup", WhenBusy::Queue);
    let steer1 = input("one", WhenBusy::Steer);
    let steer2 = input("two", WhenBusy::Steer);
    for pending in [&withdraw, &followup, &steer1, &steer2] {
        assert_eq!(
            kernel.submit(id, pending.clone()).await.unwrap().status,
            ReceiptStatus::Pending
        );
    }
    kernel.withdraw(id, withdraw.receipt).await.unwrap();
    assert_eq!(
        kernel.submit(id, withdraw).await.unwrap().status,
        ReceiptStatus::Withdrawn
    );
    assert!(matches!(
        kernel.withdraw(id, first.receipt).await,
        Err(Error::Rejected(Rejection::NotPending))
    ));
    drop(kernel.watch(id, None));
    echo.release.notify_one();
    let records = through_turn(&mut kernel.watch(id, Some(page.through)), 2).await;
    assert_eq!(echo.calls.lock().unwrap().as_slice(), ["block", "second"]);
    let inputs = records
        .iter()
        .filter_map(|r| match r.entry {
            Entry::Input { receipt, .. } => Some((r.turn, receipt)),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        inputs,
        [
            (1, steer1.receipt),
            (1, steer2.receipt),
            (2, followup.receipt)
        ]
    );
    let requests = model.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[1].messages.last().unwrap().text_estimate(), "two");
    assert_eq!(requests[1].history_len, 0);
    assert_eq!(
        requests[2].messages.last().unwrap().text_estimate(),
        "followup"
    );
    let ends = records
        .iter()
        .filter_map(|r| match r.entry {
            Entry::TurnEnd {
                outcome: Outcome::Completed,
                usage,
            } => Some(usage.total_tokens),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(ends, [Some(20), None]);
    assert!(records.iter().all(|r| r.at_ms == 500));
    let kernel = kernel.reopen(path).await.unwrap();
    assert_eq!(kernel.submit(id, first).await.unwrap(), receipt);
    assert_eq!(model.request_count(), 3);
    let replay = through_turn(&mut kernel.watch(id, Some(0)), 2).await;
    assert_eq!(replay[page.through as usize..], records);
    kernel.shutdown().await.unwrap();
}

#[tokio::test]
async fn an_unauthorized_proposal_is_paired_without_invocation_and_budget_stops_generation() {
    let dir = tempfile::tempdir().unwrap();
    let model = MockModel::from_stream_turns([vec![Mock::tool_call(
        "x",
        "echo",
        json!({"text":"secret"}),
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
    let mut open = chat(dir.path());
    open.mode.interaction = miumiu_core::permission::InteractionMode::Plan;
    let id = kernel.open(open).await.unwrap();
    let mut sub = input("bounded", WhenBusy::Reject);
    sub.budget.calls = Some(1);
    kernel.submit(id, sub).await.unwrap();
    let records = through_turn(&mut kernel.watch(id, Some(0)), 1).await;
    assert!(echo.calls.lock().unwrap().is_empty());
    assert_eq!(model.request_count(), 1);
    assert!(model.requests()[0].tools.is_empty());
    assert!(!records.iter().any(|r| matches!(r.entry, Entry::Intent(_))));
    assert!(records.iter().any(|r| matches!(
        r.entry,
        Entry::Outcome {
            attempt: 0,
            result: ToolResult::Err(_),
            ..
        }
    )));
    assert!(
        matches!(&records.last().unwrap().entry, Entry::TurnEnd { outcome: Outcome::Failed(msg), .. } if msg.contains("budget exhausted"))
    );
    kernel.shutdown().await.unwrap();
}

#[tokio::test]
async fn lost_acknowledgement_stops_a_live_tool_and_reopen_finds_the_receipt() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("store");
    let echo = Arc::new(Echo::read());
    let model =
        MockModel::from_stream_turns([vec![Mock::tool_call("x", "echo", json!({"text":"block"}))]]);
    let fault = FaultStore {
        inner: mmdb::Store::create(&root).unwrap(),
        fail: Box::new(|batch| !batch[0].state.queue.is_empty()),
        after_write: true,
    };
    let kernel = Kernel::start(
        fault,
        Drivers {
            tools: echo.clone(),
            ..drivers(dir.path(), model.clone())
        },
    )
    .unwrap();
    let id = kernel.open(chat(dir.path())).await.unwrap();
    kernel
        .submit(id, input("initial", WhenBusy::Reject))
        .await
        .unwrap();
    timeout(Duration::from_secs(5), echo.entered.notified())
        .await
        .unwrap();
    let sub = input("queued", WhenBusy::Queue);
    assert!(kernel.submit(id, sub.clone()).await.is_err());
    timeout(Duration::from_secs(5), echo.cancelled.notified())
        .await
        .unwrap();
    assert!(matches!(
        kernel.withdraw(id, sub.receipt).await,
        Err(Error::Stopped)
    ));
    let kernel = kernel.reopen(root).await.unwrap();
    assert_eq!(
        kernel.submit(id, sub).await.unwrap().status,
        ReceiptStatus::Withdrawn
    );
    assert_eq!(model.request_count(), 1);
    kernel.shutdown().await.unwrap();
}

#[tokio::test]
async fn independent_trees_refuse_overlapping_writes_without_poisoning_the_writer() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("store");
    let echo = Arc::new(Echo::default());
    let model = MockModel::from_stream_turns([
        vec![Mock::tool_call("x", "echo", json!({"text":"block"}))],
        vec![Mock::tool_call("y", "echo", json!({"text":"forbidden"}))],
        vec![Mock::text("refused")],
        vec![Mock::text("released")],
        vec![Mock::tool_call(
            "z",
            "echo",
            json!({"text":"after release"}),
        )],
        vec![Mock::text("done")],
    ]);
    let kernel = Kernel::start(
        mmdb::Store::create(root).unwrap(),
        Drivers {
            tools: echo.clone(),
            ..drivers(dir.path(), model)
        },
    )
    .unwrap();
    let a = kernel.open(chat(dir.path())).await.unwrap();
    let b = kernel.open(chat(dir.path())).await.unwrap();
    kernel
        .submit(a, input("first", WhenBusy::Reject))
        .await
        .unwrap();
    timeout(Duration::from_secs(5), echo.entered.notified())
        .await
        .unwrap();
    kernel
        .submit(b, input("overlap", WhenBusy::Reject))
        .await
        .unwrap();
    let mut watch = kernel.watch(b, Some(0));
    let conflict = through_turn(&mut watch, 1).await;
    assert!(conflict.iter().any(|r| matches!(
        r.entry,
        Entry::Outcome {
            attempt: 0,
            result: ToolResult::Err(_),
            ..
        }
    )));
    assert!(!conflict.iter().any(|r| matches!(r.entry, Entry::Intent(_))));
    echo.release.notify_one();
    through_turn(&mut kernel.watch(a, None), 1).await;
    kernel
        .submit(b, input("later", WhenBusy::Reject))
        .await
        .unwrap();
    through_turn(&mut watch, 2).await;
    assert_eq!(
        echo.calls.lock().unwrap().as_slice(),
        ["block", "after release"]
    );
    kernel.shutdown().await.unwrap();
}

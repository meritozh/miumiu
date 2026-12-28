use super::*;
use crate::llm::providers::mock::MockStreamEvent as Mock;
use control::{approval, required};
use miumiu_core::{decide::ReceiptStatus, entry::Outcome};
use serde_json::json;
use tokio::time::{advance, pause, resume, timeout, Duration};

const WAIT: Duration = Duration::from_secs(10);

fn call(text: &str) -> Vec<Mock> {
    vec![Mock::tool_call("tool", "echo", json!({"text":text}))]
}

fn asking(dir: &Path, model: MockModel) -> Kernel {
    Kernel::start(
        mmdb::Store::create(dir.join("store")).unwrap(),
        Drivers {
            tools: Arc::new(Echo::default()),
            ..drivers(dir, model)
        },
    )
    .unwrap()
}

#[tokio::test]
async fn pending_approvals_keep_their_sessions() {
    let dir = tempfile::tempdir().unwrap();
    let kernel = asking(
        dir.path(),
        MockModel::from_stream_turns([call("chat"), call("answered"), call("other")]),
    );
    let chat = kernel.open(required(dir.path())).await.unwrap();
    let other = kernel.open(required(dir.path())).await.unwrap();
    let mut inbox = kernel.inbox(None);
    kernel
        .submit(chat, input("chat", WhenBusy::Reject))
        .await
        .unwrap();
    let (first, _) = approval(&mut inbox).await;
    kernel
        .submit(other, input("other", WhenBusy::Reject))
        .await
        .unwrap();
    let (answered, row) = approval(&mut inbox).await;
    assert_eq!(row.session, other);
    kernel
        .answer(answered, row.gate.revision, Answer::Accept)
        .await
        .unwrap();
    let (second, _) = approval(&mut inbox).await;
    let pending = kernel.inbox(None).next().await.unwrap();
    assert_eq!(
        pending
            .gates
            .iter()
            .map(|(id, row)| (*id, row.session, row.root))
            .collect::<Vec<_>>(),
        [(first, chat, chat), (second, other, other)]
    );
    kernel.stop(chat).await.unwrap();
    through_turn(&mut kernel.watch(chat, None), 1).await;
    let remaining = kernel.inbox(None).next().await.unwrap();
    assert_eq!(remaining.gates.len(), 1);
    assert_eq!(remaining.gates[0].0, second);
    kernel.stop(other).await.unwrap();
    through_turn(&mut kernel.watch(other, None), 1).await;
    kernel.shutdown().await.unwrap();
}

async fn next_gate_change(inbox: &mut Inbox, mut previous: CommitCursor) -> InboxPage {
    timeout(WAIT, async {
        loop {
            let page = inbox.next().await.unwrap();
            assert_eq!(page.previous, Some(previous));
            if !page.gates.is_empty() {
                return page;
            }
            assert_eq!(page.hints.sessions, page.cursor);
            previous = page.cursor;
        }
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn the_ledger_announces_what_starts_and_stops_waiting() {
    let dir = tempfile::tempdir().unwrap();
    let kernel = asking(
        dir.path(),
        MockModel::from_stream_turns([
            call("decline"),
            vec![Mock::text("ok")],
            call("stop"),
            call("expire"),
        ]),
    );
    let id = kernel.open(required(dir.path())).await.unwrap();
    let mut inbox = kernel.inbox(None);
    let mut previous = inbox.next().await.unwrap().cursor;
    let mut watch = kernel.watch(id, None);
    for (turn, action) in [(1, "decline"), (2, "stop"), (3, "expire")] {
        let sub = input(action, WhenBusy::Reject);
        let receipt = kernel.submit(id, sub.clone()).await.unwrap();
        let open = next_gate_change(&mut inbox, previous).await;
        let [(gate, row)] = open.gates.as_slice() else {
            panic!("{open:?}")
        };
        assert_eq!(
            (row.session, row.gate.turn, row.gate.revision),
            (id, turn, 1)
        );
        assert_eq!(row.gate.answer, None);
        assert_eq!(kernel.submit(id, sub).await.unwrap(), receipt);
        let answer = match action {
            "decline" => {
                kernel.answer(*gate, 1, Answer::Decline).await.unwrap();
                Answer::Decline
            }
            "stop" => {
                kernel.stop(id).await.unwrap();
                Answer::Interrupted
            }
            _ => {
                // Let the live approval timer fire, without a wall-clock wait.
                pause();
                advance(Duration::from_secs(15 * 60 + 1)).await;
                resume();
                Answer::Interrupted
            }
        };
        let closed = next_gate_change(&mut inbox, open.cursor).await;
        let [(resolved, row)] = closed.gates.as_slice() else {
            panic!("{closed:?}")
        };
        assert_eq!(resolved, gate);
        assert_eq!(row.gate.revision, 2);
        assert_eq!(row.gate.answer, Some(answer));
        assert!(matches!(
            kernel.answer(*gate, 1, Answer::Accept).await,
            Err(Error::Rejected(Rejection::StaleGate))
        ));
        let records = through_turn(&mut watch, turn).await;
        assert_eq!(
            records
                .iter()
                .filter(|r| matches!(r.entry, Entry::Gate { .. }))
                .count(),
            1
        );
        assert!(kernel.inbox(None).next().await.unwrap().gates.is_empty());
        previous = closed.cursor;
    }
    kernel.shutdown().await.unwrap();
}

/// Keep a physical call in flight so every enqueue and withdrawal crosses
/// the real writer while the turn slot is occupied.
struct Held {
    kernel: Kernel,
    id: SessionId,
    echo: Arc<Echo>,
    model: MockModel,
}

impl Held {
    async fn start(store: impl Store + 'static, cwd: &Path, rest: Vec<Vec<Mock>>) -> Self {
        let echo = Arc::new(Echo::read());
        let model = MockModel::from_stream_turns(std::iter::once(call("block")).chain(rest));
        let kernel = Kernel::start(
            store,
            Drivers {
                tools: echo.clone(),
                ..drivers(cwd, model.clone())
            },
        )
        .unwrap();
        let id = kernel.open(chat(cwd)).await.unwrap();
        kernel
            .submit(id, input("initial", WhenBusy::Reject))
            .await
            .unwrap();
        timeout(WAIT, echo.entered.notified()).await.unwrap();
        Self {
            kernel,
            id,
            echo,
            model,
        }
    }

    async fn pending(&self, sub: &Submission) -> Receipt {
        let receipt = self.kernel.submit(self.id, sub.clone()).await.unwrap();
        assert_eq!(receipt.status, ReceiptStatus::Pending);
        receipt
    }
}

#[tokio::test]
async fn inbox_enqueue_replay_claim_withdraw_steps_and_recovery() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store");
    let held = Held::start(
        mmdb::Store::create(&path).unwrap(),
        dir.path(),
        vec![vec![Mock::text("done")], vec![Mock::text("next")]],
    )
    .await;
    let id = held.id;
    let gone = input("withdraw", WhenBusy::Queue);
    let next = input("next", WhenBusy::Queue);
    let first = held.pending(&gone).await;
    assert_eq!(first, held.pending(&gone).await);
    held.pending(&next).await;
    let kernel = held.kernel;
    let changed = Submission {
        when_busy: WhenBusy::Steer,
        ..gone.clone()
    };
    assert!(matches!(
        kernel.submit(id, changed).await,
        Err(Error::Rejected(Rejection::Conflict))
    ));
    kernel.withdraw(id, gone.receipt).await.unwrap();
    held.echo.release.notify_one();
    let records = through_turn(&mut kernel.watch(id, None), 2).await;
    let second = records.iter().find(|r| r.turn == 2).unwrap();
    assert!(matches!(second.entry,Entry::Input{receipt,..} if receipt == next.receipt));
    assert!(matches!(
        kernel.withdraw(id, next.receipt).await,
        Err(Error::Rejected(Rejection::NotPending))
    ));
    let kernel = kernel.reopen(path).await.unwrap();
    assert_eq!(
        kernel.submit(id, gone).await.unwrap(),
        Receipt {
            status: ReceiptStatus::Withdrawn,
            ..first
        }
    );
    assert_eq!(
        kernel.submit(id, next.clone()).await.unwrap().status,
        ReceiptStatus::Accepted(second.seq)
    );
    assert_eq!(held.model.request_count(), 3);
    let preview = kernel.purge(id, None).await.unwrap();
    kernel.purge(id, Some(preview.digest)).await.unwrap();
    assert!(matches!(
        kernel.submit(id, next).await,
        Err(Error::Rejected(Rejection::Gone))
    ));
    kernel.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_step_consumes_pending_steers_in_session_order_and_leaves_followups_queued() {
    let dir = tempfile::tempdir().unwrap();
    let held = Held::start(
        mmdb::Store::create(dir.path().join("store")).unwrap(),
        dir.path(),
        vec![
            call("block"),
            vec![Mock::text("finished")],
            vec![Mock::text("followed up")],
        ],
    )
    .await;
    let first = input("first", WhenBusy::Steer);
    let later = input("later", WhenBusy::Queue);
    let second = input("second", WhenBusy::Steer);
    for sub in [&first, &later, &second] {
        held.pending(sub).await;
    }
    held.echo.release.notify_one();
    timeout(WAIT, held.echo.entered.notified()).await.unwrap();
    held.pending(&later).await;
    let requests = held.model.requests();
    let messages = &requests[1].messages;
    let tail: Vec<_> = messages[messages.len() - 2..]
        .iter()
        .map(|m| m.text_estimate())
        .collect();
    assert_eq!(tail, ["first", "second"]);
    held.echo.release.notify_one();
    let records = through_turn(&mut held.kernel.watch(held.id, None), 2).await;
    let delivered: Vec<_> = records
        .iter()
        .filter_map(|r| match r.entry {
            Entry::Input { receipt, .. } => Some((r.turn, receipt)),
            _ => None,
        })
        .skip(1)
        .collect();
    assert_eq!(
        delivered,
        [(1, first.receipt), (1, second.receipt), (2, later.receipt)]
    );
    held.kernel.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_queued_message_waits_for_a_turn_slot() {
    let dir = tempfile::tempdir().unwrap();
    let held = Held::start(
        mmdb::Store::create(dir.path().join("store")).unwrap(),
        dir.path(),
        vec![
            vec![Mock::text("other session")],
            vec![Mock::text("done")],
            vec![Mock::text("slot free")],
        ],
    )
    .await;
    let gone = input("withdraw", WhenBusy::Queue);
    let next = input("next", WhenBusy::Queue);
    held.pending(&gone).await;
    held.pending(&next).await;
    let kernel = &held.kernel;
    kernel.withdraw(held.id, gone.receipt).await.unwrap();
    assert_eq!(
        kernel.submit(held.id, gone).await.unwrap().status,
        ReceiptStatus::Withdrawn
    );
    let other = kernel.open(chat(dir.path())).await.unwrap();
    kernel
        .submit(other, input("independent", WhenBusy::Reject))
        .await
        .unwrap();
    through_turn(&mut kernel.watch(other, None), 1).await;
    assert_eq!(held.model.request_count(), 2);
    held.pending(&next).await;
    held.echo.release.notify_one();
    let rows = through_turn(&mut kernel.watch(held.id, None), 2).await;
    let pos = rows
        .iter()
        .position(|r| matches!(r.entry, Entry::TurnEnd { .. }))
        .unwrap();
    assert!(matches!(rows[pos+1].entry,Entry::Input{receipt,..} if receipt == next.receipt));
    assert!(matches!(
        rows.last().unwrap().entry,
        Entry::TurnEnd {
            outcome: Outcome::Completed,
            ..
        }
    ));
    assert_eq!(held.model.request_count(), 4);
    held.kernel.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_queued_message_outlives_a_failed_read_of_its_session() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store");
    let queued = input("still pending", WhenBusy::Queue);
    let key = queued.receipt;
    // MMDB reads the session version in the same transaction as promotion.
    // Fail that transaction before writing the accepted receipt.
    let store = FaultStore {
        inner: mmdb::Store::create(&path).unwrap(),
        fail: Box::new(move |batch| {
            batch.iter().any(|c| {
                c.receipts
                    .get(&key)
                    .is_some_and(|r| matches!(r.status, ReceiptStatus::Accepted(_)))
            })
        }),
        after_write: false,
    };
    let held = Held::start(store, dir.path(), vec![vec![Mock::text("done")]]).await;
    let pending = held.pending(&queued).await;
    let id = held.id;
    held.echo.release.notify_one();
    timeout(WAIT, held.kernel.supervisor.root.cancelled())
        .await
        .unwrap();
    assert!(matches!(
        held.kernel.submit(id, queued.clone()).await,
        Err(Error::Stopped)
    ));
    held.kernel.shutdown().await.unwrap();
    let db = mmdb::Store::open(&path).unwrap();
    assert_eq!(db.snapshot().receipt(id, key).unwrap(), Some(pending));
    assert_eq!(
        db.snapshot().state(id).unwrap().unwrap().queue.front(),
        Some(&queued)
    );
    // Rule 7 fences dispatch. On restart an unstarted input is withdrawn
    // with an audit notice, never implicitly resubmitted.
    let kernel = Kernel::start(db, drivers(dir.path(), held.model.clone())).unwrap();
    assert_eq!(
        kernel.submit(id, queued).await.unwrap().status,
        ReceiptStatus::Withdrawn
    );
    let page = kernel.watch(id, None).next().await.unwrap();
    assert!(
        matches!(page.records.last().unwrap().entry,Entry::WithdrawnOnRestart{receipt} if receipt == key)
    );
    assert!(!page.records.iter().any(|r| r.turn > 1));
    assert_eq!(held.model.request_count(), 2);
    kernel.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_queued_message_withdrawn_while_its_session_cannot_be_read_ends_at_once() {
    for after_write in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store");
        let queued = input("withdraw now", WhenBusy::Queue);
        let key = queued.receipt;
        let store = FaultStore {
            inner: mmdb::Store::create(&path).unwrap(),
            fail: Box::new(move |batch| {
                batch.iter().any(|c| {
                    c.receipts
                        .get(&key)
                        .is_some_and(|r| r.status == ReceiptStatus::Withdrawn)
                })
            }),
            after_write,
        };
        let held = Held::start(store, dir.path(), vec![]).await;
        held.pending(&queued).await;
        let id = held.id;
        let result = timeout(WAIT, held.kernel.withdraw(id, key)).await.unwrap();
        assert!(matches!(result, Err(Error::Store(StoreError::Io(_)))));
        timeout(WAIT, held.echo.cancelled.notified()).await.unwrap();
        assert!(matches!(
            held.kernel.withdraw(id, key).await,
            Err(Error::Stopped)
        ));
        let kernel = held.kernel.reopen(path).await.unwrap();
        assert_eq!(
            kernel.submit(id, queued).await.unwrap().status,
            ReceiptStatus::Withdrawn
        );
        let page = kernel.watch(id, None).next().await.unwrap();
        let notices = page
            .records
            .iter()
            .filter(|r| matches!(r.entry,Entry::WithdrawnOnRestart{receipt} if receipt==key))
            .count();
        assert_eq!(notices, usize::from(!after_write));
        assert!(!page
            .records
            .iter()
            .any(|r| matches!(r.entry,Entry::Input{receipt,..} if receipt == key)));
        assert_eq!(held.model.request_count(), 1);
        kernel.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn settings_and_sessions_coalesce_without_losing_resumable_cursors() {
    let dir = tempfile::tempdir().unwrap();
    let kernel = asking(dir.path(), MockModel::default());
    let mut inbox = kernel.inbox(None);
    let empty = inbox.next().await.unwrap();
    assert_eq!(empty.previous, None);
    assert_eq!(empty.cursor, CommitCursor(0));
    let refresh = inbox.current().await.unwrap();
    assert_eq!(refresh.previous, Some(empty.cursor));
    assert_eq!(refresh.cursor, empty.cursor);
    assert_eq!(refresh.hints, empty.hints);
    assert!(refresh.gates.is_empty());
    assert!(matches!(
        kernel.setting(SettingKey::Project(String::new())).await,
        Err(Error::Rejected(Rejection::InvalidInput))
    ));
    let project = SettingKey::Project("id".into());
    let ui = SettingKey::Ui("layout".into());
    let session = kernel.open(chat(dir.path())).await.unwrap();
    let (a, b) = tokio::join!(
        kernel.set_setting(project.clone(), 0, Some(json!("a"))),
        kernel.set_setting(project.clone(), 0, Some(json!("b"))),
    );
    assert!(matches!(
        (a, b),
        (Ok(1), Err(Error::SettingConflict { current: 1 }))
            | (Err(Error::SettingConflict { current: 1 }), Ok(1))
    ));
    let value = kernel.setting(project.clone()).await.unwrap().unwrap();
    assert_eq!(kernel.projects().await.unwrap(), [value]);
    kernel
        .set_setting(ui.clone(), 0, Some(json!(null)))
        .await
        .unwrap();
    kernel.set_setting(project, 1, None).await.unwrap();
    assert!(kernel.projects().await.unwrap().is_empty());
    let page = inbox.next().await.unwrap();
    assert_eq!(page.previous, Some(empty.cursor));
    assert_eq!(page.cursor, CommitCursor(4));
    assert_eq!(page.hints.sessions, CommitCursor(1));
    assert_eq!(page.hints.projects, CommitCursor(4));
    assert_eq!(page.hints.ui, CommitCursor(3));
    assert_eq!(page.hints.memory, CommitCursor(0));
    let kernel = kernel.reopen(dir.path().join("store")).await.unwrap();
    let replay = kernel.inbox(Some(empty.cursor)).next().await.unwrap();
    assert_eq!(replay.hints, page.hints);
    assert_eq!(replay.previous, Some(empty.cursor));
    assert_eq!(
        kernel.setting(ui).await.unwrap().unwrap().value,
        json!(null)
    );
    let digest = kernel.purge(session, None).await.unwrap().digest;
    kernel.purge(session, Some(digest)).await.unwrap();
    for from in [page.cursor, CommitCursor(u64::MAX)] {
        let reset = kernel.inbox(Some(from)).next().await.unwrap();
        assert_eq!(reset.previous, None);
        assert_eq!(reset.hints.sessions, CommitCursor(5));
        assert_eq!(reset.hints.projects, page.hints.projects);
    }
    kernel.shutdown().await.unwrap();
}

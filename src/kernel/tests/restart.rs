use super::*;
use crate::{
    agents::acp::peer::{Modes, Prompted, Script},
    llm::providers::mock::MockStreamEvent as Mock,
};
use external::{answer, expert, peer};
use miumiu_core::{
    decide::ReceiptStatus,
    entry::{Ask, ExternalUpdate, Outcome, ResourceClaim, ToolResult},
    permission::InteractionMode,
    tool::ApprovalClass,
};
use serde_json::json;
use tokio::time::{timeout, Duration};

async fn claims(kernel: &Kernel) -> Vec<mmdb::store::Claim> {
    kernel
        .reader
        .read(|db| Ok(db.claims().collect::<Result<Vec<_>, _>>()?))
        .await
        .unwrap()
}

pub(super) async fn check_interrupted(kernel: &Kernel, id: SessionId, writable: bool) {
    let rows = kernel.watch(id, None).next().await.unwrap().records;
    let intent = rows
        .iter()
        .find_map(|r| match &r.entry {
            Entry::Intent(intent) => Some(intent),
            _ => None,
        })
        .unwrap();
    let results: Vec<_> = rows
        .iter()
        .filter_map(|r| match &r.entry {
            Entry::Outcome { call, result, .. } => Some((*call, result)),
            _ => None,
        })
        .collect();
    let expected = if writable {
        ToolResult::EffectUnknown
    } else {
        ToolResult::Interrupted
    };
    assert_eq!(results, [(intent.call, &expected)]);
    assert!(matches!(
        rows.last().unwrap().entry,
        Entry::TurnEnd {
            outcome: Outcome::Interrupted,
            ..
        }
    ));
    assert!(!rows.iter().any(|r| matches!(r.entry, Entry::Model { .. })));
    let inbox = kernel.inbox(None).next().await.unwrap();
    let held = claims(kernel).await;
    if writable {
        let [claim] = held.as_slice() else {
            panic!("{held:?}")
        };
        assert_eq!((claim.session, claim.turn), (id, 1));
        assert_eq!(intent.claim.as_ref(), Some(&claim.resource));
        let [(_, row)] = inbox.gates.as_slice() else {
            panic!("{inbox:?}")
        };
        assert_eq!(row.session, id);
        assert_eq!(
            row.gate.ask,
            Ask::ConfirmEffect {
                call: intent.call,
                claim: claim.resource.clone()
            }
        );
    } else {
        assert!(inbox.gates.is_empty());
        assert!(held.is_empty());
    }
}

#[test]
fn a_restart_ends_an_unobservable_attempt_by_what_it_may_have_changed() {
    for (mode, accepted) in [
        (InteractionMode::Plan, false),
        (InteractionMode::Plan, true),
        (InteractionMode::Default, true),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store");
        let (drivers, agent) = peer(
            dir.path(),
            Script::answering([Prompted::UntilCancelled { chunk: "draft" }]),
        );
        let mut open = expert(dir.path());
        open.mode.interaction = mode;
        let boundary: fn(&Entry) -> bool = if accepted {
            |e| {
                matches!(
                    e,
                    Entry::External {
                        update: ExternalUpdate::Accepted { .. },
                        ..
                    }
                )
            }
        } else {
            |e| matches!(e, Entry::ExternalPrompt { .. })
        };
        let cut = crash::interrupt(&path, drivers.clone(), open, boundary);
        let kernel = crash::reopen(&path, drivers, &cut);
        crash::runtime().block_on(async {
            check_interrupted(&kernel, cut.id, mode != InteractionMode::Plan).await;
            assert_eq!(
                agent.seen.lock().unwrap().prompts.len(),
                usize::from(accepted)
            );
            kernel.shutdown().await.unwrap();
        });
    }
}

#[tokio::test]
async fn an_unobservable_attempt_ends_by_its_restart_policy() {
    for mode in [InteractionMode::Plan, InteractionMode::Default] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store");
        // The peer has answered. Losing the local terminal batch leaves
        // insertion evidence, never a recoverable answer or a resumable turn.
        let store = FaultStore {
            inner: mmdb::Store::create(&path).unwrap(),
            fail: Box::new(|batch| {
                batch.iter().flat_map(|c| &c.entries).any(|r| {
                    matches!(
                        r.entry,
                        Entry::TurnEnd {
                            outcome: Outcome::Completed,
                            ..
                        }
                    )
                })
            }),
            after_write: false,
        };
        let (drivers, agent) = peer(dir.path(), Script::answering([answer("lost answer")]));
        let kernel = Kernel::start(store, drivers).unwrap();
        let mut open = expert(dir.path());
        open.mode.interaction = mode;
        let id = kernel.open(open).await.unwrap();
        let sub = input("review", WhenBusy::Reject);
        let receipt = kernel.submit(id, sub.clone()).await.unwrap();
        timeout(Duration::from_secs(10), kernel.supervisor.root.cancelled())
            .await
            .unwrap();
        let kernel = kernel.reopen(path.clone()).await.unwrap();
        check_interrupted(&kernel, id, mode != InteractionMode::Plan).await;
        let first = kernel.watch(id, None).next().await.unwrap();
        let kernel = kernel.reopen(path).await.unwrap();
        assert_eq!(kernel.submit(id, sub).await.unwrap(), receipt);
        let again = kernel.watch(id, None).next().await.unwrap();
        assert_eq!((again.cursor, again.records), (first.cursor, first.records));
        assert_eq!(agent.seen.lock().unwrap().prompts.len(), 1);
        kernel.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn an_attempt_left_for_reconciliation_keeps_its_lease() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store");
    let (drivers, agent) = peer(
        dir.path(),
        Script::answering([Prompted::Widen("auto"), answer("after review")]),
    );
    let kernel = Kernel::start(mmdb::Store::create(&path).unwrap(), drivers).unwrap();
    let id = kernel.open(expert(dir.path())).await.unwrap();
    kernel
        .submit(id, input("work", WhenBusy::Reject))
        .await
        .unwrap();
    through_turn(&mut kernel.watch(id, None), 1).await;
    let (gate, row) = control::approval(&mut kernel.inbox(None)).await;
    assert!(
        matches!(row.gate.ask,Ask::ConfirmEffect{claim:ResourceClaim::Workspace(ref p),..} if p == dir.path())
    );
    let kernel = kernel.reopen(path).await.unwrap();
    check_interrupted(&kernel, id, true).await;
    let other = kernel.open(expert(dir.path())).await.unwrap();
    kernel
        .submit(other, input("overlap", WhenBusy::Reject))
        .await
        .unwrap();
    let mut watch = kernel.watch(other, None);
    let refused = through_turn(&mut watch, 1).await;
    assert!(!refused.iter().any(|r| matches!(r.entry, Entry::Intent(_))));
    assert!(matches!(
        refused.last().unwrap().entry,
        Entry::TurnEnd {
            outcome: Outcome::Failed(_),
            ..
        }
    ));
    assert_eq!(agent.seen.lock().unwrap().prompts.len(), 1);
    assert_eq!(claims(&kernel).await[0].session, id);
    kernel
        .resolve(gate, "checked the workspace".into(), Resolution::Applied)
        .await
        .unwrap();
    assert!(claims(&kernel).await.is_empty());
    kernel
        .submit(other, input("new task", WhenBusy::Reject))
        .await
        .unwrap();
    let allowed = through_turn(&mut watch, 2).await;
    assert!(matches!(
        allowed.last().unwrap().entry,
        Entry::TurnEnd {
            outcome: Outcome::Completed,
            ..
        }
    ));
    assert_eq!(agent.seen.lock().unwrap().prompts.len(), 2);
    kernel.shutdown().await.unwrap();
}

/// Two real policy classes with scripted effects. Reads may proceed in a
/// workspace whose prior write is still awaiting Owner reconciliation.
#[derive(Default)]
struct Workspace(Echo);

#[async_trait::async_trait]
impl ToolHost for Workspace {
    fn snapshot(&self, session: &SessionSpec) -> anyhow::Result<Vec<ToolOffer>> {
        let mut read = self.0.snapshot(session)?.pop().unwrap();
        read.definition.name = "read".into();
        read.effect = ToolEffectContract::read_only();
        let mut write = read.clone();
        write.definition.name = "write".into();
        write.effect =
            ToolEffectContract::non_idempotent_write().with_approval(ApprovalClass::WorkspaceEdit);
        Ok(vec![read, write])
    }

    async fn invoke(&self, call: Invocation<'_>, stop: CancellationToken) -> Completion {
        self.0.invoke(call, stop).await
    }
}

#[tokio::test]
async fn a_queued_message_waits_for_a_turn_left_for_reconciliation() {
    // D4 changes the legacy expectation. The slot frees at Interrupted,
    // while the ConfirmEffect gate continues to fence only overlapping writes.
    let dir = tempfile::tempdir().unwrap();
    let work = dir.path().join("workspace");
    let independent = dir.path().join("other");
    std::fs::create_dir(&work).unwrap();
    std::fs::create_dir(&independent).unwrap();
    let tools = Arc::new(Workspace::default());
    let read = |s| Mock::tool_call("read", "read", json!({"text":s}));
    let write = |s| Mock::tool_call("write", "write", json!({"text":s}));
    let model = MockModel::from_stream_turns([
        vec![read("block"), write("uncertain")],
        vec![read("allowed"), write("overlap")],
        vec![Mock::text("next answer")],
        vec![write("disjoint")],
        vec![Mock::text("written")],
    ]);
    let kernel = Kernel::start(
        mmdb::Store::create(dir.path().join("store")).unwrap(),
        Drivers {
            tools: tools.clone(),
            ..drivers(&work, model.clone())
        },
    )
    .unwrap();
    let id = kernel.open(chat(&work)).await.unwrap();
    kernel
        .submit(id, input("first", WhenBusy::Reject))
        .await
        .unwrap();
    timeout(Duration::from_secs(10), tools.0.entered.notified())
        .await
        .unwrap();
    let queued = input("and now?", WhenBusy::Queue);
    assert_eq!(
        kernel.submit(id, queued.clone()).await.unwrap().status,
        ReceiptStatus::Pending
    );
    tools.0.release.notify_one();
    let rows = through_turn(&mut kernel.watch(id, None), 2).await;
    let end = rows
        .iter()
        .position(|r| {
            matches!(
                r.entry,
                Entry::TurnEnd {
                    outcome: Outcome::Interrupted,
                    ..
                }
            )
        })
        .unwrap();
    assert!(matches!(rows[end+1].entry,Entry::Input{receipt,..} if receipt == queued.receipt));
    assert!(rows.iter().any(|r| r.turn == 2
        && matches!(
            r.entry,
            Entry::Outcome {
                attempt: 0,
                result: ToolResult::Err(_),
                ..
            }
        )));
    assert!(matches!(
        rows.last().unwrap().entry,
        Entry::TurnEnd {
            outcome: Outcome::Completed,
            ..
        }
    ));
    assert_eq!(
        model.requests()[1].messages.last().unwrap().text_estimate(),
        "and now?"
    );
    let (gate, row) = control::approval(&mut kernel.inbox(None)).await;
    assert!(
        matches!(row.gate.ask,Ask::ConfirmEffect{claim:ResourceClaim::Workspace(ref p),..} if p == &work)
    );
    let other = kernel.open(chat(&independent)).await.unwrap();
    kernel
        .submit(other, input("elsewhere", WhenBusy::Reject))
        .await
        .unwrap();
    through_turn(&mut kernel.watch(other, None), 1).await;
    assert_eq!(
        tools.0.calls.lock().unwrap().as_slice(),
        ["block", "uncertain", "allowed", "disjoint"]
    );
    assert_eq!(
        claims(&kernel).await,
        [mmdb::store::Claim {
            resource: ResourceClaim::Workspace(work),
            session: id,
            turn: 1
        }]
    );
    kernel
        .resolve(gate, "verified change".into(), Resolution::Applied)
        .await
        .unwrap();
    assert!(claims(&kernel).await.is_empty());
    kernel.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_driver_that_never_started_fails_its_attempt_as_not_started() {
    let dir = tempfile::tempdir().unwrap();
    let script = Script {
        modes: Modes::None,
        ..Script::answering([])
    };
    let (drivers, agent) = peer(dir.path(), script);
    let kernel = Kernel::start(
        mmdb::Store::create(dir.path().join("store")).unwrap(),
        drivers,
    )
    .unwrap();
    let id = kernel.open(expert(dir.path())).await.unwrap();
    kernel
        .submit(id, input("review", WhenBusy::Reject))
        .await
        .unwrap();
    let rows = through_turn(&mut kernel.watch(id, None), 1).await;
    assert!(
        matches!(&rows.last().unwrap().entry, Entry::TurnEnd{outcome:Outcome::Failed(reason),..}
        if reason.contains("the agent offers no session modes")),
        "{rows:?}"
    );
    assert!(!rows.iter().any(|r| matches!(
        r.entry,
        Entry::Intent(_) | Entry::ExternalPrompt { .. } | Entry::Outcome { .. }
    )));
    assert!(agent.seen.lock().unwrap().prompts.is_empty());
    assert!(kernel.inbox(None).next().await.unwrap().gates.is_empty());
    assert!(claims(&kernel).await.is_empty());
    kernel.shutdown().await.unwrap();
}

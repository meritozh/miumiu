use super::*;
use crate::llm::providers::mock::MockStreamEvent as Mock;
use control::{approval, required};
use miumiu_core::{
    budget::Budget,
    entry::{Ask, Outcome, ResourceClaim, ToolResult},
    tool::ApprovalClass,
};
use serde_json::json;
use tokio::time::{timeout, Duration};

#[derive(Default)]
pub(super) struct Family(pub(super) Echo);

#[async_trait::async_trait]
impl ToolHost for Family {
    fn snapshot(&self, session: &SessionSpec) -> anyhow::Result<Vec<ToolOffer>> {
        let mut tools = self.0.snapshot(session)?;
        tools.push(ToolOffer {
            definition: ToolDefinition {
                name: "delegate".into(),
                description: "delegate".into(),
                parameters: json!({}),
            },
            effect: ToolEffectContract::non_idempotent_write().with_approval(ApprovalClass::Child),
            execution: Execution::Builtin,
            revision: "1".into(),
        });
        Ok(tools)
    }
    async fn invoke(&self, call: Invocation<'_>, stop: CancellationToken) -> Completion {
        assert_eq!(call.intent.policy.tool, "echo");
        self.0.invoke(call, stop).await
    }
}

fn delegate() -> Mock {
    Mock::tool_call("child", "delegate", json!({"task":"small task"}))
}

pub(super) fn echo(text: &str) -> Mock {
    Mock::tool_call("echo", "echo", json!({"text":text}))
}

fn spent() -> Mock {
    Mock::final_response_with_total_tokens(10)
}

#[tokio::test]
async fn incognito_root_is_searchable_by_its_owner_while_its_child_has_no_memory() {
    let dir = tempfile::tempdir().unwrap();
    let model = MockModel::from_stream_turns([
        vec![delegate()],
        vec![Mock::text("child answer")],
        vec![Mock::text("done")],
    ]);
    let kernel = Kernel::start(
        mmdb::Store::create(dir.path().join("store")).unwrap(),
        Drivers {
            tools: Arc::new(Family::default()),
            ..drivers(dir.path(), model)
        },
    )
    .unwrap();
    let mut open = chat(dir.path());
    open.features = open.features.without("private", KNOWLEDGE_MEMORY).unwrap();
    let root = kernel.open(open).await.unwrap();
    kernel
        .submit(root, input("go", WhenBusy::Reject))
        .await
        .unwrap();
    let records = through_turn(&mut kernel.watch(root, None), 1).await;
    let child = records
        .iter()
        .find_map(|r| match r.entry {
            Entry::Child { session, .. } => Some(session),
            _ => None,
        })
        .unwrap();
    let spec = kernel.head(child).await.unwrap().head.spec;
    assert!(!spec.features.contains_feature_id(KNOWLEDGE_MEMORY));
    assert!(!spec.disclose_memory);
    assert!(matches!(
        kernel.search_sessions(" ".into(), 1).await,
        Err(Error::Rejected(Rejection::InvalidInput))
    ));
    let found = kernel.search_sessions("go".into(), 1).await.unwrap();
    assert_eq!(found.hits.len(), 1);
    assert_eq!(found.hits[0].root, root);
    assert_eq!(found.hits[0].excerpt.as_deref(), Some("go"));
    kernel.shutdown().await.unwrap();
}

#[tokio::test]
async fn child_decline_matches_its_root_once_and_disappears_with_the_tree() {
    let dir = tempfile::tempdir().unwrap();
    let model = MockModel::from_stream_turns([
        vec![delegate()],
        vec![echo("proposed")],
        vec![Mock::text("child done")],
        vec![Mock::text("done")],
    ]);
    let kernel = Kernel::start(
        mmdb::Store::create(dir.path().join("store")).unwrap(),
        Drivers {
            tools: Arc::new(Family::default()),
            ..drivers(dir.path(), model)
        },
    )
    .unwrap();
    let root = kernel.open(required(dir.path())).await.unwrap();
    kernel
        .submit(root, input("shared", WhenBusy::Reject))
        .await
        .unwrap();
    let (gate, row) = approval(&mut kernel.inbox(None)).await;
    assert_eq!(row.root, root);
    assert_ne!(row.session, root);
    let reason = "shared confidential";
    kernel
        .answer(
            gate,
            row.gate.revision,
            Answer::DeclineWithReason(reason.into()),
        )
        .await
        .unwrap();
    through_turn(&mut kernel.watch(root, None), 1).await;
    for query in ["confidential", "shared"] {
        let found = kernel.search_sessions(query.into(), 10).await.unwrap();
        assert_eq!(found.hits.len(), 1);
        assert_eq!(found.hits[0].root, root);
        assert_eq!(found.hits[0].excerpt.as_deref(), Some(reason));
    }
    let preview = kernel.purge(root, None).await.unwrap();
    assert!(preview.sessions.contains(&row.session));
    kernel.purge(root, Some(preview.digest)).await.unwrap();
    let found = kernel
        .search_sessions("confidential".into(), 10)
        .await
        .unwrap();
    assert!(found.hits.is_empty());
    kernel.shutdown().await.unwrap();
}

#[tokio::test]
async fn child_gates_route_to_the_root_and_spend_and_loans_return_in_the_end_batch() {
    let dir = tempfile::tempdir().unwrap();
    let family = Arc::new(Family::default());
    let model = MockModel::from_stream_turns([
        vec![echo("first"), delegate(), echo("shared"), spent()],
        vec![echo("shared"), spent()],
        vec![Mock::text("child answer"), spent()],
        vec![Mock::text("done"), spent()],
    ]);
    let fault = FaultStore {
        inner: mmdb::Store::create(dir.path().join("store")).unwrap(),
        fail: Box::new(|batch| {
            for change in batch {
                for r in &change.entries {
                    match r.entry {
                        Entry::Child { session, .. } => {
                            assert_eq!(batch[0].session, change.session);
                            assert_eq!(batch[1].session, session);
                            assert!(batch[1].head.is_some());
                            assert!(change.turn.as_ref().unwrap().claims.is_empty());
                            assert!(batch[2]
                                .turn
                                .as_ref()
                                .unwrap()
                                .claims
                                .contains(&ResourceClaim::Unknown));
                        }
                        Entry::ChildEnd { .. } => {
                            assert!(matches!(
                                batch[0].entries.last().unwrap().entry,
                                Entry::TurnEnd { .. }
                            ));
                            assert!(batch[0].turn.as_ref().unwrap().claims.is_empty());
                            assert!(change
                                .turn
                                .as_ref()
                                .unwrap()
                                .claims
                                .contains(&ResourceClaim::Unknown));
                        }
                        _ => {}
                    }
                }
            }
            false
        }),
        after_write: false,
    };
    let kernel = Kernel::start(
        fault,
        Drivers {
            tools: family.clone(),
            ..drivers(dir.path(), model.clone())
        },
    )
    .unwrap();
    let root = kernel.open(required(dir.path())).await.unwrap();
    let mut inbox = kernel.inbox(None);
    let mut sub = input("go", WhenBusy::Reject);
    sub.budget = Budget {
        calls: Some(4),
        tokens: Some(100),
        deadline_ms: Some(50000),
    };
    kernel.submit(root, sub).await.unwrap();
    let (first, row) = approval(&mut inbox).await;
    assert_eq!(row.session, root);
    kernel.answer(first, 1, Answer::Accept).await.unwrap();
    let (gate, row) = approval(&mut inbox).await;
    let child = row.session;
    assert_eq!(row.root, root);
    assert_ne!(child, root);
    let (claims, budget) = kernel
        .reader
        .read(move |db| {
            Ok((
                db.claims().collect::<Result<Vec<_>, _>>()?,
                db.turn(child, 1)?.unwrap().budget,
            ))
        })
        .await
        .unwrap();
    assert_eq!(claims.len(), 1);
    assert_eq!(claims[0].session, child);
    assert_eq!(
        budget,
        Budget {
            calls: Some(1),
            tokens: Some(80),
            deadline_ms: Some(50000)
        }
    );
    assert!(matches!(
        kernel.submit(child, input("other", WhenBusy::Queue)).await,
        Err(Error::Rejected(Rejection::Denied))
    ));
    kernel
        .answer(gate, 1, Answer::AcceptForSession)
        .await
        .unwrap();
    let records = through_turn(&mut kernel.watch(root, None), 1).await;
    assert_eq!(
        family.0.calls.lock().unwrap().as_slice(),
        ["first", "shared", "shared"]
    );
    assert!(records.iter().any(|r|matches!(&r.entry,Entry::ChildEnd{summary, outcome:Outcome::Completed,..} if summary=="child answer")));
    assert!(
        matches!(records.last().unwrap().entry,Entry::TurnEnd{outcome:Outcome::Completed,usage} if usage.total_tokens==Some(40))
    );
    let requests = model.requests();
    assert_eq!(requests.len(), 4);
    assert_eq!(requests[1].messages[0].text_estimate(), "small task");
    assert!(!requests[1].tools.iter().any(|t| t.name == "delegate"));
    kernel
        .reader
        .read(move |db| {
            let parent = db.session(root)?.unwrap();
            assert_eq!(parent.turn.unwrap().budget.tokens, Some(60));
            assert_eq!(parent.state.grants.len(), 1);
            let child = db.session(child)?.unwrap();
            assert!(child.state.grants.is_empty());
            let features = &child.head.spec.features;
            features
                .ensure_attenuates(&parent.head.spec.features)
                .unwrap();
            assert!(!features.contains_feature_id(miumiu_core::profiles::ORCHESTRATION_DELEGATE));
            assert_eq!(db.claims().count(), 0);
            Ok(())
        })
        .await
        .unwrap();
    let preview = kernel.purge(root, None).await.unwrap();
    assert_eq!(preview.sessions.len(), 2);
    assert!(preview.sessions.contains(&child));
    assert!(matches!(
        kernel.purge(child, None).await,
        Err(Error::Rejected(Rejection::Denied))
    ));
    kernel.purge(root, Some(preview.digest)).await.unwrap();
    assert!(matches!(
        kernel.watch(child, None).next().await,
        Err(Error::NotFound)
    ));
    kernel
        .reader
        .read(move |db| {
            assert!(db.gate(gate)?.is_none());
            assert_eq!(
                db.blob_refcount(miumiu_core::session::BlobRef::of(b"small task"))?,
                0
            );
            Ok(())
        })
        .await
        .unwrap();
    kernel.shutdown().await.unwrap();
}

#[tokio::test]
async fn cancellation_joins_the_child_first_and_recovery_quarantines_a_lent_write() {
    for crash in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store");
        let family = Arc::new(Family::default());
        let model =
            MockModel::from_stream_turns([vec![echo("write"), delegate()], vec![echo("block")]]);
        let kernel = Kernel::start(
            mmdb::Store::create(&path).unwrap(),
            Drivers {
                tools: family.clone(),
                ..drivers(dir.path(), model.clone())
            },
        )
        .unwrap();
        let root = kernel.open(chat(dir.path())).await.unwrap();
        kernel
            .submit(root, input("go", WhenBusy::Reject))
            .await
            .unwrap();
        timeout(Duration::from_secs(5), family.0.entered.notified())
            .await
            .unwrap();
        let child = kernel
            .reader
            .read(|db| Ok(db.claims().next().unwrap()?.session))
            .await
            .unwrap();
        assert_ne!(root, child);
        let kernel = if crash {
            kernel.reopen(path).await.unwrap()
        } else {
            kernel.stop(root).await.unwrap();
            kernel
        };
        let parent = through_turn(&mut kernel.watch(root, None), 1).await;
        let child_records = through_turn(&mut kernel.watch(child, None), 1).await;
        let expected = if crash {
            Outcome::Interrupted
        } else {
            Outcome::Cancelled
        };
        assert!(
            matches!(&parent.last().unwrap().entry,Entry::TurnEnd{outcome,..} if *outcome==expected)
        );
        assert!(
            matches!(&parent[parent.len()-2].entry,Entry::ChildEnd{outcome,..} if *outcome==expected)
        );
        assert!(
            matches!(&child_records.last().unwrap().entry,Entry::TurnEnd{outcome,..} if *outcome==expected)
        );
        assert_eq!(model.request_count(), 2);
        let gates = kernel.inbox(None).next().await.unwrap().gates;
        assert_eq!(gates.len(), usize::from(crash));
        if crash {
            assert_eq!((gates[0].1.session, gates[0].1.root), (child, root));
            assert!(matches!(gates[0].1.gate.ask, Ask::ConfirmEffect { .. }));
            assert!(child_records.iter().any(|r| matches!(
                r.entry,
                Entry::Outcome {
                    result: ToolResult::EffectUnknown,
                    ..
                }
            )));
            kernel
                .resolve(gates[0].0, "checked".into(), Resolution::Applied)
                .await
                .unwrap();
        }
        assert_eq!(
            kernel
                .reader
                .read(|db| Ok(db.claims().count()))
                .await
                .unwrap(),
            0
        );
        kernel.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn the_parent_keeps_its_closing_call_and_never_invokes_a_wider_child() {
    let dir = tempfile::tempdir().unwrap();
    let family = Arc::new(Family::default());
    let model = MockModel::from_stream_turns([
        vec![delegate()],
        vec![Mock::text("closed")],
        vec![Mock::tool_call(
            "d",
            "delegate",
            json!({"task":"go","runtimeMode":"full-access"}),
        )],
        vec![Mock::text("closed")],
    ]);
    let kernel = Kernel::start(
        mmdb::Store::create(dir.path().join("store")).unwrap(),
        Drivers {
            tools: family.clone(),
            ..drivers(dir.path(), model.clone())
        },
    )
    .unwrap();
    let id = kernel.open(required(dir.path())).await.unwrap();
    let mut watch = kernel.watch(id, Some(0));
    for turn in 1..=2 {
        let mut sub = input("go", WhenBusy::Reject);
        if turn == 1 {
            sub.budget.calls = Some(2);
        }
        kernel.submit(id, sub).await.unwrap();
        let records = through_turn(&mut watch, turn).await;
        assert!(!records
            .iter()
            .any(|r| matches!(r.entry, Entry::Child { .. })));
        assert!(records
            .iter()
            .any(|r| matches!(r.entry, Entry::Outcome { attempt: 0, .. })));
        assert!(matches!(
            records.last().unwrap().entry,
            Entry::TurnEnd {
                outcome: Outcome::Completed,
                ..
            }
        ));
    }
    assert_eq!(model.request_count(), 4);
    assert!(family.0.calls.lock().unwrap().is_empty());
    kernel.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_child_cannot_succeed_with_only_reasoning_or_empty_text() {
    let dir = tempfile::tempdir().unwrap();
    let model = MockModel::from_stream_turns([
        vec![delegate()],
        vec![Mock::reasoning("private"), Mock::text("  "), spent()],
        vec![Mock::text("no answer")],
    ]);
    let kernel = Kernel::start(
        mmdb::Store::create(dir.path().join("store")).unwrap(),
        Drivers {
            tools: Arc::new(Family::default()),
            ..drivers(dir.path(), model.clone())
        },
    )
    .unwrap();
    let root = kernel.open(chat(dir.path())).await.unwrap();
    kernel
        .submit(root, input("go", WhenBusy::Reject))
        .await
        .unwrap();
    let rows = through_turn(&mut kernel.watch(root, None), 1).await;
    assert!(rows.iter().any(|r| matches!(&r.entry,
        Entry::ChildEnd { outcome: Outcome::Failed(reason), summary, .. }
        if reason.contains("no answer") && !summary.contains("private"))));
    assert_eq!(model.request_count(), 3);
    kernel.shutdown().await.unwrap();
}

#[tokio::test]
async fn returning_a_loan_during_acp_quarantine_does_not_authorize_another_write() {
    use crate::agents::acp::peer::{Prompted, Script};
    let dir = tempfile::tempdir().unwrap();
    let (mut drivers, _) = external::peer(dir.path(), Script::answering([Prompted::Widen("auto")]));
    let family = Arc::new(Family::default());
    drivers.tools = family.clone();
    drivers.model = Arc::new(MockModel::from_stream_turns([
        vec![echo("write"), delegate(), echo("blocked")],
        vec![echo("block")],
        vec![Mock::text("child done")],
        vec![Mock::text("parent done")],
    ]));
    let kernel = Kernel::start(
        mmdb::Store::create(dir.path().join("store")).unwrap(),
        drivers,
    )
    .unwrap();
    let parent = kernel.open(chat(dir.path())).await.unwrap();
    kernel
        .submit(parent, input("work", WhenBusy::Reject))
        .await
        .unwrap();
    timeout(Duration::from_secs(10), family.0.entered.notified())
        .await
        .unwrap();
    let mut plan = external::expert(dir.path());
    plan.mode.interaction = miumiu_core::permission::InteractionMode::Plan;
    let agent = kernel.open(plan).await.unwrap();
    kernel
        .submit(agent, input("inspect", WhenBusy::Reject))
        .await
        .unwrap();
    delegation::ended(
        &through_turn(&mut kernel.watch(agent, None), 1).await,
        Outcome::Interrupted,
    );
    family.0.release.notify_one();
    let rows = through_turn(&mut kernel.watch(parent, None), 1).await;
    delegation::ended(&rows, Outcome::Completed);
    assert!(rows.iter().any(|r| matches!(
        r.entry,
        Entry::Outcome {
            attempt: 0,
            result: ToolResult::Err(_),
            ..
        }
    )));
    assert_eq!(
        family.0.calls.lock().unwrap().as_slice(),
        ["write", "block"]
    );
    let held = kernel
        .reader
        .read(|db| Ok(db.claims().collect::<Result<Vec<_>, _>>()?))
        .await
        .unwrap();
    assert_eq!(held.len(), 1);
    assert_eq!(held[0].session, agent);
    kernel.shutdown().await.unwrap();
}

#[tokio::test]
async fn absent_child_effect_requires_fresh_consent_in_a_new_sibling() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store");
    let family = Arc::new(Family::default());
    let model = MockModel::from_stream_turns([
        vec![delegate()],
        vec![echo("uncertain")],
        vec![Mock::text("inspect")],
        vec![delegate()],
        vec![echo("reworded")],
        vec![Mock::text("child done")],
        vec![Mock::text("done")],
    ]);
    let kernel = Kernel::start(
        mmdb::Store::create(&path).unwrap(),
        Drivers {
            tools: family.clone(),
            ..drivers(dir.path(), model)
        },
    )
    .unwrap();
    let root = kernel.open(chat(dir.path())).await.unwrap();
    results::submit(&kernel, root, "work", 1).await;
    let (gate, first) = approval(&mut kernel.inbox(None)).await;
    let kernel = kernel.reopen(path.clone()).await.unwrap();
    kernel
        .resolve(gate, "absent".into(), Resolution::Absent)
        .await
        .unwrap();
    let kernel = kernel.reopen(path).await.unwrap();
    kernel
        .submit(root, input("retry", WhenBusy::Reject))
        .await
        .unwrap();
    let (gate, next) = approval(&mut kernel.inbox(None)).await;
    assert_eq!(next.root, root);
    assert_ne!(next.session, first.session);
    assert_ne!(next.session, root);
    assert!(matches!(next.gate.ask, Ask::Approval { .. }));
    assert_eq!(family.0.calls.lock().unwrap().as_slice(), ["uncertain"]);
    kernel
        .answer(gate, next.gate.revision, Answer::Accept)
        .await
        .unwrap();
    through_turn(&mut kernel.watch(root, None), 2).await;
    assert_eq!(
        family.0.calls.lock().unwrap().as_slice(),
        ["uncertain", "reworded"]
    );
    kernel.shutdown().await.unwrap();
}

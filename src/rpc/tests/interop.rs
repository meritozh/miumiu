use super::*;
use futures::{stream::BoxStream, StreamExt};
use miumiu_core::permission::RuntimeMode;
use wire::{Answer, Ask, Content, GateCommand, Outcome};

type Feed<T> = BoxStream<'static, Reply<T>>;

async fn next<T>(stream: &mut Feed<T>) -> T {
    timeout(Duration::from_secs(8), stream.next())
        .await
        .expect("frame timed out")
        .expect("stream closed")
        .expect("stream error")
}

pub(super) async fn through_end(stream: &mut Feed<wire::SessionFrame>) -> Vec<wire::Entry> {
    let mut log = Vec::new();
    loop {
        let frame = next(stream).await;
        if frame.is_snapshot() {
            log.clear();
        }
        let done = frame
            .data
            .entries
            .iter()
            .any(|entry| matches!(entry.content, Content::TurnEnd { .. }));
        log.extend(frame.data.entries);
        if done {
            return log;
        }
    }
}

async fn gate(stream: &mut Feed<wire::InboxFrame>) -> wire::Gate {
    loop {
        let frame = next(stream).await;
        if let Some(gate) = frame.data.gates.into_iter().find(|g| !g.closed) {
            return gate;
        }
    }
}

async fn requiring_approval(a: &Client) -> Uuid {
    a.open(&wire::Open {
        fork: None,
        options: Some(wire::Options {
            mode: wire::Mode {
                runtime: Some(RuntimeMode::ApprovalRequired),
                interaction: None,
            },
            ..Default::default()
        }),
    })
    .await
    .unwrap()
}

fn write() -> Mock {
    Mock::tool_call(
        "one",
        "write",
        json!({"path":"note.txt","content":"approved"}),
    )
}

#[tokio::test]
async fn two_clients_share_ordered_entries_and_the_inbox_winner_alone_releases_the_write() {
    let server = Server::start([vec![write()], vec![Mock::text("complete")]]).await;
    let (a, b) = (&server.a, &server.b);
    let id = requiring_approval(a).await;
    let (mut left, mut right, mut inbox) = (a.watch(id, None), b.watch(id, None), b.inbox(None));
    let initial = next(&mut left).await;
    assert_eq!(initial, next(&mut right).await);
    assert_eq!((initial.previous, initial.cursor), (None, 0));
    assert!(next(&mut inbox).await.data.gates.is_empty());
    let msg = input("Write a note");
    a.input(id, msg.clone()).await.unwrap();
    let offered = gate(&mut inbox).await;
    assert!(matches!(offered.ask, Ask::Approval { .. }));
    assert_eq!((offered.root, offered.session), (id, id));
    let file = server.app.workspace().join("note.txt");
    assert!(!file.exists());
    let accept = GateCommand::Answer {
        revision: offered.revision,
        answer: Answer::Accept,
    };
    b.gate(offered.id, &accept).await.unwrap();
    conflict(a.gate(offered.id, &accept).await, None);
    assert!(next(&mut a.inbox(None)).await.data.gates.is_empty());
    let closed = next(&mut inbox).await;
    assert!(closed
        .data
        .gates
        .iter()
        .any(|g| g.id == offered.id && g.closed));
    let (l, r) = tokio::join!(through_end(&mut left), through_end(&mut right));
    assert_eq!(l, r);
    for (i, entry) in l.iter().enumerate() {
        assert_eq!(entry.seq, i as u64 + 1);
    }
    assert!(
        matches!(l.first().unwrap().content,Content::Input{receipt_id,..} if receipt_id==msg.receipt_id)
    );
    assert_eq!(
        l.iter()
            .filter(|e| matches!(e.content, Content::Verdict { .. }))
            .count(),
        1
    );
    assert!(matches!(
        l.last().unwrap().content,
        Content::TurnEnd {
            outcome: Outcome::Completed,
            ..
        }
    ));
    assert_eq!(fs::read_to_string(file).unwrap(), "approved");
    let from = wire::Cursor {
        era: initial.era,
        cursor: 1,
    };
    let replay = through_end(&mut b.watch(id, Some(from))).await;
    assert_eq!(replay, l[1..]);
    // Keep both sockets alive while cancelling the server. The tracked
    // writers must release their subscriptions before shutdown can finish.
    server.shutdown().await;
}

#[tokio::test]
async fn dropping_watch_does_not_stop_a_turn_and_withdraw_is_bound_to_the_receipt() {
    let server = Server::start([vec![write()]]).await;
    let (a, b) = (&server.a, &server.b);
    let id = requiring_approval(a).await;
    let mut stream = a.watch(id, None);
    next(&mut stream).await;
    a.input(id, input("write")).await.unwrap();
    let offered = gate(&mut b.inbox(None)).await;
    drop(stream);
    let queued = input("later");
    assert_eq!(
        b.input(id, queued.clone()).await.unwrap(),
        wire::Receipt::Pending
    );
    assert_eq!(a.session(id).await.unwrap().queued, 1);
    let rows = a.sessions().await.unwrap();
    let summary = rows.iter().find(|s| s.head.id == id).unwrap();
    assert_eq!(summary.pending, [queued.receipt_id]);
    b.withdraw(id, summary.pending[0]).await.unwrap();
    assert!(a.session(id).await.unwrap().pending.is_empty());
    assert_eq!(
        a.input(id, queued.clone()).await.unwrap(),
        wire::Receipt::Withdrawn
    );
    b.stop(id).await.unwrap();
    let log = through_end(&mut a.watch(id, None)).await;
    assert!(matches!(
        log.last().unwrap().content,
        Content::TurnEnd {
            outcome: Outcome::Cancelled,
            ..
        }
    ));
    assert!(!log.iter().any(
        |e| matches!(e.content,Content::Input{receipt_id,..} if receipt_id==queued.receipt_id)
    ));
    assert!(!server.app.workspace().join("note.txt").exists());
    conflict(
        b.gate(
            offered.id,
            &GateCommand::Answer {
                revision: offered.revision,
                answer: Answer::Accept,
            },
        )
        .await,
        None,
    );
    server.shutdown().await;
}

#[tokio::test]
async fn dispatched_edit_failure_requires_owner_evidence_before_resolution() {
    let edit = Mock::tool_call(
        "missing",
        "edit",
        json!({"path":"missing.txt","oldText":"a","newText":"b"}),
    );
    let server = Server::start([vec![edit]]).await;
    let (a, b) = (&server.a, &server.b);
    let id = a.open(&wire::Open::default()).await.unwrap();
    let mut inbox = b.inbox(None);
    a.input(id, input("edit")).await.unwrap();
    let review = gate(&mut inbox).await;
    assert!(matches!(review.ask, Ask::ConfirmEffect { .. }));
    let resolve = |evidence: &str| GateCommand::Resolve {
        evidence: evidence.into(),
        resolution: wire::Resolution::Absent,
    };
    assert!(matches!(
        b.gate(review.id, &resolve(" ")).await,
        Err(RpcError::InvalidInput(_))
    ));
    b.gate(review.id, &resolve("target still absent"))
        .await
        .unwrap();
    conflict(a.gate(review.id, &resolve("already checked")).await, None);
    assert!(next(&mut a.inbox(None)).await.data.gates.is_empty());
    server.shutdown().await;
}

#[tokio::test]
async fn era_mismatch_and_invalid_cursors_reset_both_streams_and_settings_invalidate_at_rest() {
    let server = Server::start([]).await;
    let (a, b) = (&server.a, &server.b);
    let id = a.open(&wire::Open::default()).await.unwrap();
    let session = next(&mut b.watch(id, None)).await;
    let mut inbox = b.inbox(None);
    let initial = next(&mut inbox).await;
    assert!(initial.is_snapshot());
    for invalid in [
        wire::Cursor {
            era: "old".into(),
            cursor: 0,
        },
        wire::Cursor {
            era: initial.era.clone(),
            cursor: u64::MAX,
        },
    ] {
        assert_eq!(next(&mut a.watch(id, Some(invalid.clone()))).await, session);
        assert_eq!(next(&mut a.inbox(Some(invalid))).await, initial);
    }
    a.update_settings(&wire::UpdateSettingsRequest {
        appearance: Some("dark".into()),
        ..Default::default()
    })
    .await
    .unwrap();
    let hint = next(&mut inbox).await;
    assert_eq!(hint.previous, Some(initial.cursor));
    assert_eq!(hint.cursor, initial.cursor);
    assert!(hint.data.hints.settings > initial.data.hints.settings);
    a.set_title(id, Some("updated".into())).await.unwrap();
    let change = next(&mut inbox).await;
    assert!(change.data.hints.sessions > hint.cursor);
    assert_eq!(next(&mut b.inbox(Some(hint.position()))).await, change);
    let digest = a.preview_purge(id).await.unwrap().digest;
    a.purge(id, digest).await.unwrap();
    assert!(next(&mut b.inbox(Some(change.position())))
        .await
        .is_snapshot());
    server.shutdown().await;
}

#[tokio::test]
async fn settings_hint_refreshes_the_live_chat_route_without_overwriting_the_saved_default() {
    use crate::llm::types::ReasoningEffort;
    let server = Server::start([]).await;
    let (a, b) = (&server.a, &server.b);
    let mut inbox = b.inbox(None);
    let initial = next(&mut inbox).await;
    let route = wire::ModelRouteRequest {
        model: "fixture".into(),
        reasoning_effort: Some(ReasoningEffort::High),
    };
    a.set_chat_route(&route).await.unwrap();
    let live = next(&mut inbox).await;
    assert_eq!(live.position(), initial.position());
    assert!(live.data.hints.settings > initial.data.hints.settings);
    let current = b.bootstrap().await.unwrap().chat_route.unwrap();
    let saved = b.settings().await.unwrap().chat_route.unwrap();
    assert_eq!(current.reasoning_effort, Some(ReasoningEffort::High));
    assert_eq!(saved.reasoning_effort, None);

    let save = wire::UpdateSettingsRequest {
        chat_route: Some(route),
        ..Default::default()
    };
    assert!(!a.update_settings(&save).await.unwrap().restart_required);
    assert!(next(&mut inbox).await.data.hints.settings > live.data.hints.settings);
    let saved = b.settings().await.unwrap().chat_route.unwrap();
    assert_eq!(saved.reasoning_effort, current.reasoning_effort);
    server.shutdown().await;
}

#[tokio::test]
async fn memory_operations_publish_inbox_hints_and_preserve_revision_conflicts() {
    use wire::{MemoryClass, MemoryQuery};
    let server = Server::start([]).await;
    let (a, b) = (&server.a, &server.b);
    let mut inbox = b.inbox(None);
    let before = next(&mut inbox).await;
    let add = wire::Remember {
        operation: Uuid::new_v4(),
        class: MemoryClass::Personal,
        scope: wire::Scope::Global,
        text: "short answers".into(),
    };
    let first = a.remember(&add).await.unwrap();
    let changed = next(&mut inbox).await;
    assert_eq!(changed.previous, Some(before.cursor));
    assert!(changed.data.hints.memory > before.data.hints.memory);
    assert_eq!(b.remember(&add).await.unwrap().id, first.id);
    let other = a
        .remember(&wire::Remember {
            operation: Uuid::new_v4(),
            class: MemoryClass::Knowledge,
            scope: wire::Scope::Global,
            text: "fixture".into(),
        })
        .await
        .unwrap();
    let mut q = MemoryQuery {
        limit: Some(1),
        ..Default::default()
    };
    let page = b.memories(&q).await.unwrap();
    assert_eq!(
        page.distillation,
        miumiu_core::memory::DistillationState::Active
    );
    assert_eq!(page.memories[0].id, first.id);
    q.after = page.next;
    assert_eq!(b.memories(&q).await.unwrap().memories[0].id, other.id);
    let revised = a
        .revise(
            first.id,
            &wire::Revise {
                operation: Uuid::new_v4(),
                expected_revision: first.revision,
                text: "clear answers".into(),
            },
        )
        .await
        .unwrap();
    let forget = |expected_revision| wire::Forget {
        operation: Uuid::new_v4(),
        expected_revision,
    };
    conflict(
        b.forget(first.id, &forget(first.revision)).await,
        Some(revised.revision),
    );
    assert_eq!(a.clear_memory().await.unwrap(), 0);
    assert_eq!(b.memory(first.id).await.unwrap().memory.text, revised.text);
    assert!(
        b.forget(first.id, &forget(revised.revision))
            .await
            .unwrap()
            .forgotten
    );
    assert_eq!(
        a.memories(&MemoryQuery::default())
            .await
            .unwrap()
            .memories
            .len(),
        1
    );
    server.shutdown().await;
}

#[tokio::test]
async fn runtime_profile_without_memory_denies_both_read_and_write() {
    let server=Server::configured([],|config|{
        config["agents"]=json!({"defaultProfile":"reader","profiles":{
            "reader":{"id":"reader","revision":1,"features":[{"feature":miumiu_core::profiles::WORKSPACE_READ}]}
        }});
    }).await;
    assert!(matches!(
        server.a.memories(&wire::MemoryQuery::default()).await,
        Err(RpcError::Unavailable(_))
    ));
    assert!(matches!(
        server.b.clear_memory().await,
        Err(RpcError::Unavailable(_))
    ));
    server.shutdown().await;
}

#[tokio::test]
async fn configured_turn_limits_apply_without_changing_receipt_identity() {
    let call = Mock::tool_call("read", "read", json!({"path":"note.txt"}));
    let server = Server::configured([vec![call], vec![Mock::text("must not run")]], |config| {
        let mut agents =
            serde_json::to_value(plugin_config::AgentProfilesConfig::default()).unwrap();
        agents["runBudget"] = json!({"maxModelIterations":1,"maxDurationSecs":60});
        config["agents"] = agents;
        config["harnesses"] = json!({
            "review":{"kind":"acp","command":"unused","modes":{"plan":"plan"}}
        });
    })
    .await;
    assert_eq!(server.a.profiles().await.unwrap()[0].id, "review");
    let candidates = server.b.candidates().await.unwrap();
    assert_eq!(candidates.len(), 1);
    assert_eq!(candidates[0].id, "builtin");
    let unmetered = wire::Open {
        options: Some(wire::Options {
            agent: wire::Agent::External {
                profile: "review".into(),
            },
            ..Default::default()
        }),
        ..Default::default()
    };
    assert!(matches!(
        server.b.open(&unmetered).await,
        Err(RpcError::InvalidInput(_))
    ));
    let id = server.a.open(&wire::Open::default()).await.unwrap();
    let message = input("read");
    let receipt = server.a.input(id, message.clone()).await.unwrap();
    let log = through_end(&mut server.b.watch(id, None)).await;
    assert!(
        matches!(&log.last().unwrap().content,Content::TurnEnd{outcome:Outcome::Failed(error),..} if error.contains("budget exhausted"))
    );
    assert_eq!(server.b.input(id, message.clone()).await.unwrap(), receipt);
    server.shutdown().await;
}

#[tokio::test]
async fn concurrent_mode_patches_preserve_both_clients_changes() {
    use miumiu_core::permission::InteractionMode;

    let server = Server::start([]).await;
    let id = server.a.open(&wire::Open::default()).await.unwrap();
    let plan = wire::Mode {
        interaction: Some(InteractionMode::Plan),
        ..Default::default()
    };
    let ask = wire::Mode {
        runtime: Some(RuntimeMode::ApprovalRequired),
        ..Default::default()
    };
    let (a, b) = tokio::join!(
        server.a.change_mode(id, &plan),
        server.b.change_mode(id, &ask),
    );
    a.unwrap();
    b.unwrap();
    let session = server.a.session(id).await.unwrap();
    assert_eq!(session.mode.runtime, RuntimeMode::ApprovalRequired);
    assert_eq!(session.mode.interaction, InteractionMode::Plan);
    assert_eq!(session.through, 2);
    server.shutdown().await;
}

#[tokio::test]
async fn mode_reply_and_latest_fork_use_committed_state_even_during_a_gate() {
    use miumiu_core::permission::InteractionMode;
    let server = Server::start([vec![Mock::text("first")], vec![write()]]).await;
    let (a, b) = (&server.a, &server.b);
    let id = requiring_approval(a).await;
    let latest = wire::ForkRequest {
        session: id,
        at: None,
    };
    let empty = b
        .open(&wire::Open {
            fork: Some(latest.clone()),
            options: None,
        })
        .await
        .unwrap();
    assert_eq!(
        b.session(empty).await.unwrap().head.forked_from.unwrap().at,
        0
    );

    a.input(id, input("first")).await.unwrap();
    let prefix = through_end(&mut b.watch(id, None)).await;
    let end = prefix.last().unwrap().seq;
    a.input(id, input("write")).await.unwrap();
    let _pending = gate(&mut b.inbox(None)).await;
    let wider = wire::Mode {
        runtime: Some(RuntimeMode::FullAccess),
        ..Default::default()
    };
    let wire::ModeChange::NeedsBranch { mode } = b.change_mode(id, &wider).await.unwrap() else {
        panic!("wider mode changed the original session")
    };
    assert_eq!(mode.interaction, InteractionMode::Default);
    assert_eq!(mode.runtime, RuntimeMode::FullAccess);
    assert_eq!(
        a.session(id).await.unwrap().mode.runtime,
        RuntimeMode::ApprovalRequired
    );
    let fork = b
        .open(&wire::Open {
            fork: Some(latest),
            options: Some(wire::Options {
                mode: wider,
                ..Default::default()
            }),
        })
        .await
        .unwrap();
    let branch = b.session(fork).await.unwrap();
    assert_eq!(
        branch.head.forked_from,
        Some(wire::Fork {
            session: id,
            at: end
        })
    );
    assert_eq!(branch.mode, mode);
    assert_eq!(through_end(&mut b.watch(fork, None)).await, prefix);
    a.stop(id).await.unwrap();
    server.shutdown().await;
}

#[tokio::test]
async fn review_confirms_the_displayed_revision_and_forget_fences_new_proposals() {
    let proposal = |statement: &str| {
        vec![Mock::tool_call(
            "proposal",
            "remember",
            json!({"statement":statement,"class":"feedback"}),
        )]
    };
    let server = Server::start([
        proposal("prefer samples"),
        vec![Mock::text("done")],
        proposal("prefer examples"),
        vec![Mock::text("done")],
    ])
    .await;
    let (a, b) = (&server.a, &server.b);
    let review = wire::MemoryQuery {
        review: true,
        ..Default::default()
    };
    let id = a.open(&wire::Open::default()).await.unwrap();
    a.input(id, input("remember my preference")).await.unwrap();
    through_end(&mut a.watch(id, None)).await;
    let page = b.memories(&review).await.unwrap();
    assert_eq!(page.memories.len(), 1);
    let item = &page.memories[0];
    assert_eq!(item.class, wire::MemoryClass::Feedback);
    assert_eq!(item.tier, wire::Tier::Inferred);
    let confirm = wire::ConfirmMemory {
        operation: Uuid::new_v4(),
        expected_revision: item.revision,
        text: Some("prefer examples".into()),
    };
    let saved = a.confirm_memory(item.id, &confirm).await.unwrap();
    assert_eq!(saved.tier, wire::Tier::OwnerConfirmed);
    assert_eq!(saved.text, "prefer examples");
    assert_eq!(saved.sources.len(), 1);
    assert_eq!(
        b.confirm_memory(item.id, &confirm).await.unwrap().revision,
        saved.revision
    );
    conflict(
        b.confirm_memory(
            item.id,
            &wire::ConfirmMemory {
                operation: Uuid::new_v4(),
                text: None,
                ..confirm
            },
        )
        .await,
        Some(saved.revision),
    );
    assert!(b.memories(&review).await.unwrap().memories.is_empty());
    b.forget(
        saved.id,
        &wire::Forget {
            operation: Uuid::new_v4(),
            expected_revision: saved.revision,
        },
    )
    .await
    .unwrap();
    let other = a.open(&wire::Open::default()).await.unwrap();
    a.input(other, input("remember my preference"))
        .await
        .unwrap();
    through_end(&mut a.watch(other, None)).await;
    assert!(a
        .memories(&wire::MemoryQuery::default())
        .await
        .unwrap()
        .memories
        .is_empty());
    server.shutdown().await;
}

#[tokio::test]
async fn project_memories_require_scope_and_stay_out_of_review_when_owner_written() {
    let server = Server::start([]).await;
    let mut add = wire::Remember {
        operation: Uuid::new_v4(),
        class: wire::MemoryClass::Project,
        scope: wire::Scope::Global,
        text: "Use Markdown".into(),
    };
    assert!(matches!(
        server.a.remember(&add).await,
        Err(RpcError::InvalidInput(_))
    ));
    add.scope = wire::Scope::Project("notes".into());
    let saved = server.a.remember(&add).await.unwrap();
    assert_eq!(saved.scope, add.scope);
    assert_eq!(saved.class, add.class);
    assert_eq!(saved.tier, wire::Tier::OwnerStated);
    let query = wire::MemoryQuery {
        class: Some(add.class),
        review: true,
        ..Default::default()
    };
    assert!(server.b.memories(&query).await.unwrap().memories.is_empty());
    server.shutdown().await;
}

#[tokio::test]
async fn a_gateway_update_publishes_a_fresh_inventory_and_normalized_default() {
    let server = Server::start([]).await;
    let client = &server.a;
    let patch = wire::MagpieOverride {
        base_url: Some("localhost:8/".into()),
        api_key: Some("confidential-test-key".into()),
        clear_api_key: false,
    };
    let preview = client.probe_magpie(&patch).await.unwrap();
    assert_eq!(preview.base_url.as_deref(), Some("http://localhost:8"));
    assert_ne!(
        client.bootstrap().await.unwrap().magpie.base_url,
        preview.base_url
    );
    let update = wire::UpdateSettingsRequest {
        magpie: Some(patch),
        chat_route: Some(wire::ModelRouteRequest {
            model: "fixture".into(),
            reasoning_effort: Some(crate::llm::types::ReasoningEffort::Max),
        }),
        ..Default::default()
    };
    let saved = client.update_settings(&update).await.unwrap();
    assert!(!saved.restart_required);
    assert_eq!(
        saved.settings.magpie.api_key_masked.as_deref(),
        Some("••••-key")
    );
    let live = server.b.bootstrap().await.unwrap();
    assert_eq!(live.magpie.base_url, preview.base_url);
    assert_eq!(live.magpie.models, preview.models);
    assert_eq!(
        live.chat_route.unwrap().reasoning_effort,
        Some(crate::llm::types::ReasoningEffort::High)
    );
    assert!(!serde_json::to_string(&saved)
        .unwrap()
        .contains("confidential"));
    server.shutdown().await;
}

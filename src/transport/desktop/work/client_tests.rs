use super::*;

#[tokio::test]
async fn a_window_open_during_startup_observes_the_disabled_profile() {
    let dir = tempfile::tempdir().unwrap();
    let (handle, channels) = channel();
    let mut updates = handle.snapshots();
    let initial = updates.borrow_and_update().clone();
    let reason = "Profile lacks work capability";
    run(
        DaemonClient::disconnected_for_test(),
        dir.path().to_str().unwrap().to_owned(),
        Some(reason.to_owned()),
        channels,
        CancellationToken::new(),
    )
    .await;
    updates.changed().await.unwrap();
    let disabled = updates.borrow_and_update();
    assert!(disabled.revision > initial.revision);
    assert_eq!(disabled.unavailable_reason.as_deref(), Some(reason));
}

fn sync(cursor: u64) -> WorkSync {
    WorkSync {
        store_identity: "fixture-store".into(),
        change_cursor: cursor,
        inbox_revision: cursor + 1,
    }
}
fn request() -> Submission {
    Submission::Create(WorkCreateRequest {
        operation_id: OperationId::new(),
        related_work: None,
        related_artifacts: vec![],
        spec: ResearchSpec {
            personal_goal: None,
            harness: Default::default(),
            coding: None,
            goal: "Read a fixture".into(),
            requirements: vec!["A report".into()],
            constraints: vec![],
            directories: vec![PathBuf::from("/tmp")],
            web_origins: vec![],
            completion: CompletionPolicy::HumanReview,
            budget: WorkBudget::default(),
        },
    })
}
fn pending() -> PendingOperation {
    PendingOperation {
        store_identity: "fixture-store".into(),
        minimum_change_cursor: 0,
        draft_key: "draft".into(),
        request: request(),
        outcome: None,
        quarantined: false,
        busy: false,
        error: None,
    }
}
fn actor(root: &str) -> WorkClient {
    WorkClient {
        client: DaemonClient::disconnected_for_test(),
        state: WorkClientState {
            available: true,
            ..Default::default()
        },
        outbox: Outbox::open(root).unwrap(),
        requests: tokio::task::JoinSet::new(),
        pending: HashMap::new(),
        sequence: 0,
        epoch: 0,
        visible: true,
        list_dirty: false,
        detail_dirty: false,
        inbox_dirty: false,
        cursor: None,
        target: 0,
        changes_retry: None,
        suppress_toasts: true,
        looked_up: HashSet::new(),
        stream_position: None,
        reconnect_position: None,
    }
}

#[tokio::test]
async fn export_completion_after_navigation_remains_bound_to_the_saved_version() {
    let dir = tempfile::tempdir().unwrap();
    let mut client = actor(dir.path().to_str().unwrap());
    let work = WorkId::new();
    let pin = RecordPin {
        record: mmdb::context::ContextRef {
            era: mmdb::native_memory::EraId::new(),
            owner: "fixture".into(),
            kind: mmdb::context::RecordKind::Object,
            id: ulid::Ulid::new(),
        },
        revision: 1,
    };
    client.epoch = 2;
    client.state.exporting = true;
    client.pending.insert("export".into(), 1);
    client.result(ResultEvent {
        key: "export".into(),
        sequence: 1,
        generation: 0,
        epoch: 1,
        result: Ok(Answer::Export(work, pin.clone(), "/tmp/report.md".into())),
    });
    assert!(!client.state.exporting);
    assert_eq!(
        client.state.exported_path(work, &pin),
        Some("/tmp/report.md")
    );
    let mut next = pin.clone();
    next.revision += 1;
    assert!(client.state.exported_path(work, &next).is_none());
    assert!(client.state.exported_path(WorkId::new(), &pin).is_none());
}

#[tokio::test]
async fn ordered_stream_distinguishes_late_http_from_history_rollback_and_quarantines_replay() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_str().unwrap();
    let mut client = actor(root);
    let operation = pending();
    let id = operation.request.operation();
    client.outbox.remember(operation).unwrap();
    client.state.operations = client.outbox.records().to_vec();
    client.outbox.observe(&sync(10), false).unwrap();
    client.signal(Signal::Connected(1));
    assert!(
        !client.state.connected,
        "do not submit before identifying the reopened store"
    );
    client.signal(Signal::Changed(1, sync(10)));
    assert!(client.state.connected);
    client.sync(&sync(12), false); // A projection overtook a queued SSE frame.
    client.signal(Signal::Changed(1, sync(11)));
    assert!(!client.state.identity_changed);
    assert_eq!(client.state.sync.as_ref().unwrap().change_cursor, 12);
    client.signal(Signal::Changed(1, sync(9)));
    assert!(client.state.identity_changed);
    assert!(client.outbox.records()[0].quarantined);
    client.command(WorkCommand::AcknowledgeStore);
    client.command(WorkCommand::Retry(id));
    assert!(
        client.requests.is_empty(),
        "acknowledging a store cannot authorize an old replay"
    );
    drop(client);
    let mut reopened = actor(root);
    reopened.state.operations = reopened.outbox.records().to_vec();
    assert!(reopened.state.operations[0].quarantined);
    reopened.signal(Signal::Connected(2));
    reopened.signal(Signal::Changed(2, sync(9)));
    reopened.command(WorkCommand::Retry(id));
    assert!(reopened.requests.is_empty());
    reopened.command(WorkCommand::Lookup(id));
    assert_eq!(
        reopened.requests.len(),
        1,
        "read-only reconciliation remains possible"
    );
    reopened.requests.abort_all();
    while reopened.requests.join_next().await.is_some() {}
}

#[tokio::test]
async fn stale_queries_cannot_replace_a_new_projection_or_leak_busy_operations() {
    let dir = tempfile::tempdir().unwrap();
    let mut client = actor(dir.path().to_str().unwrap());
    client.signal(Signal::Connected(1));
    client.signal(Signal::Changed(1, sync(2)));
    client.epoch = 4;
    client.pending.insert("inbox".into(), 20);
    let inbox = WorkNotifications {
        latest: None,
        page: Page {
            items: vec![],
            next: None,
        },
        unread_count: 7,
        high_water: 8,
        sync: sync(2),
        goals: Default::default(),
    };
    client.result(ResultEvent {
        key: "inbox".into(),
        sequence: 19,
        generation: 1,
        epoch: 4,
        result: Ok(Answer::Inbox(inbox.clone())),
    });
    assert!(client.state.notifications.is_none());
    client.result(ResultEvent {
        key: "inbox".into(),
        sequence: 20,
        generation: 1,
        epoch: 3,
        result: Ok(Answer::Inbox(inbox)),
    });
    assert!(client.state.notifications.is_none());
    assert!(client.inbox_dirty);
    let mut operation = pending();
    operation.busy = true;
    let id = operation.request.operation();
    client.outbox.remember(operation.clone()).unwrap();
    client.state.operations = vec![operation];
    client.pending.insert(format!("operation/{id}"), 21);
    client.state.identity_changed = true;
    client.result(ResultEvent {
        key: format!("operation/{id}"),
        sequence: 21,
        generation: 1,
        epoch: 4,
        result: Ok(Answer::Operation {
            id,
            store: "fixture-store".into(),
            status: WorkOperationStatus::Unknown,
            error: None,
        }),
    });
    assert!(!client.state.operations[0].busy);
    assert!(client.outbox.records()[0].outcome.is_none());
}

#[test]
fn frozen_journal_survives_reopen_and_rejects_changed_bodies_or_root_rebinding() {
    let dir = tempfile::tempdir().unwrap();
    let other = tempfile::tempdir().unwrap();
    let mut outbox = Outbox::open(dir.path().to_str().unwrap()).unwrap();
    let saved = pending();
    outbox.remember(saved.clone()).unwrap();
    let mut changed = saved.clone();
    if let Submission::Create(body) = &mut changed.request {
        body.spec.goal.push_str(" changed");
    }
    assert!(outbox.remember(changed).is_err());
    let reopened = Outbox::open(dir.path().to_str().unwrap()).unwrap();
    assert_eq!(
        serde_json::to_vec(&reopened.records()[0].request).unwrap(),
        serde_json::to_vec(&saved.request).unwrap()
    );
    std::fs::copy(
        dir.path().join("desktop-work-outbox-v1.json"),
        other.path().join("desktop-work-outbox-v1.json"),
    )
    .unwrap();
    assert!(Outbox::open(other.path().to_str().unwrap()).is_err());
}

#[tokio::test]
async fn failed_change_feed_waits_before_retry_and_clears_its_own_error_on_recovery() {
    let dir = tempfile::tempdir().unwrap();
    let mut client = actor(dir.path().to_str().unwrap());
    client.state.connected = true;
    client.state.available = true;
    client.target = 2;
    client.cursor = Some(1);
    client.kick();
    let failed = client.requests.join_next().await.unwrap().unwrap();
    assert_eq!(failed.key, "changes");
    assert!(failed.result.is_err());
    client.result(failed);
    client.kick();
    assert!(client.requests.is_empty());
    assert_eq!(client.cursor, Some(1));
    assert!(client.state.error.is_some());
    client.changes_retry.as_mut().unwrap().0 = std::time::Instant::now();
    client.kick();
    let mut success = client.requests.join_next().await.unwrap().unwrap();
    success.result = Ok(Answer::Changes(Page {
        items: vec![],
        next: None,
    }));
    client.result(success);
    assert_eq!(client.cursor, Some(2));
    assert!(client.state.error.is_none());
}

/// Drive the actual inbox controls. An acknowledgement must use the cursor of
/// the inbox shown, and the badge must follow the updated remote projection.
#[test]
fn nsh_inbox_marks_only_the_displayed_notification_range() {
    use nsh_core::{element::Root, prelude::*};
    use nsh_engine::EngineConfig;
    use nsh_testing::Headless;

    #[component]
    fn Inbox() -> impl IntoElement {
        use crate::transport::desktop::Section;
        let (handle, mut channels) = channel();
        let work = WorkId::new();
        let position = sync(23);
        let notice = WorkNotification {
            id: 17,
            work_id: work,
            cycle_no: 1,
            spec_revision: 2,
            work_revision: 3,
            kind: NotificationKind::Reviewable,
            target: NotificationTarget::Delivery { version: 2 },
            state: NotificationState::Pending,
            created_at_ms: 1,
            read_at_ms: None,
        };
        let mut state = WorkClientState {
            available: true,
            connected: true,
            revision: 1,
            sync: Some(position.clone()),
            notifications: Some(WorkNotifications {
                page: Page {
                    items: vec![notice],
                    next: None,
                },
                latest: None,
                unread_count: 1,
                high_water: 17,
                sync: position,
                goals: [(work, "研究报告".to_string())].into_iter().collect(),
            }),
            ..Default::default()
        };
        channels.snapshots.send_replace(Arc::new(state.clone()));
        let observed = signal(String::new());
        spawn(async move {
            while let Some(command) = channels.commands.recv().await {
                if let WorkCommand::Read {
                    request: ReadNotifications::Through { high_water },
                    binding,
                } = command
                {
                    observed.set(format!(
                        "{}@{} through {high_water}",
                        binding.store_identity, binding.minimum_change_cursor
                    ));
                    let inbox = state.notifications.as_mut().unwrap();
                    inbox.unread_count = 0;
                    inbox.page.items[0].read_at_ms = Some(2);
                    state.revision += 1;
                    channels.snapshots.send_replace(Arc::new(state.clone()));
                }
            }
        });
        let section = signal(Section::Notifications);
        view()
            .flex_1()
            .child(super::super::workspace(handle, section, signal(0)))
            .child(text(move || observed.get()))
    }
    let mut app = Headless::start(EngineConfig {
        viewport: size(px(900.), px(640.)),
        ..EngineConfig::new(Root::of::<Inbox>())
    })
    .unwrap();
    app.wait_for("研究报告").unwrap();
    app.press("全部标记已读").unwrap();
    app.wait_for("fixture-store@23 through 17").unwrap();
    app.wait_for("通知 · 0 条未读").unwrap();
}

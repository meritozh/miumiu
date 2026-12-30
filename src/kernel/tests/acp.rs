//! The nine harness ACP scenarios through the kernel and a real ACP v2 duplex.
use super::*;
use crate::agents::acp::peer::{every_option, Asking, Prompted, Script, ScriptedConnector};
use acp_core::schema as v2;
use delegation::ended;
use external::{answer, expert, peer};
use miumiu_core::{
    entry::{
        ApprovalBody, ApprovalReason, Ask, ExternalUpdate, Outcome, ResourceClaim, ToolResult,
    },
    permission::{InteractionMode, RequestKind},
    session::BlobRef,
};
use results::{answers, purge, submit};
use serde_json::{json, Value};

fn start(cwd: &Path, script: Script) -> (Kernel, ScriptedConnector) {
    let (drivers, agent) = peer(cwd, script);
    (
        Kernel::start(mmdb::Store::create(cwd.join("store")).unwrap(), drivers).unwrap(),
        agent,
    )
}

fn plan(cwd: &Path) -> OpenSession {
    let mut open = expert(cwd);
    open.mode.interaction = InteractionMode::Plan;
    open
}

fn disclosure(rows: &[Record], target: &str, prompt: &str) {
    let intent = rows
        .iter()
        .find_map(|r| match &r.entry {
            Entry::Intent(i) => Some(i),
            _ => None,
        })
        .unwrap();
    assert_eq!(intent.policy.target, target);
    assert_eq!(intent.policy.args_digest, BlobRef::of(prompt.as_bytes()).0);
    assert_eq!(rows.iter().filter(|r| crash::accepted(&r.entry)).count(), 1);
}

#[tokio::test]
async fn an_acp_agent_answers_a_chat_turn_and_continues_its_session() {
    let dir = tempfile::tempdir().unwrap();
    let release = Arc::new(Notify::new());
    let mut script = Script::answering([
        Prompted::Held {
            chunk: "first review",
            release: release.clone(),
        },
        answer("second look"),
    ]);
    script.replay = vec!["first review"];
    let (kernel, agent) = start(dir.path(), script);
    let id = kernel.open(plan(dir.path())).await.unwrap();
    kernel
        .submit(id, input("review this", WhenBusy::Reject))
        .await
        .unwrap();
    assert_eq!(
        cancel::preview(&mut kernel.watch(id, None)).await.text,
        "first review"
    );
    release.notify_one();
    let first = through_turn(&mut kernel.watch(id, None), 1).await;
    ended(&first, Outcome::Completed);
    assert_eq!(answers(&first), ["first review"]);
    let kernel = kernel.reopen(dir.path().join("store")).await.unwrap();
    let next = submit(&kernel, id, "again", 2).await;
    assert_eq!(answers(&next), ["second look"]);
    {
        let seen = agent.seen.lock().unwrap();
        assert_eq!(seen.new_sessions.len(), 1);
        assert_eq!(seen.loaded, ["session-1"]);
        assert_eq!(seen.mcp_counts, [0, 0]);
        assert_ne!(seen.keys[0], seen.keys[1]);
        disclosure(&first, "session-1", &seen.prompts[0]);
        disclosure(&next, "session-1", &seen.prompts[1]);
        assert_eq!(
            serde_json::from_str::<Value>(&seen.prompts[1]).unwrap(),
            json!([{"seq":first.last().unwrap().seq+1,"text":["again"]}])
        );
    }
    kernel.shutdown().await.unwrap();
}

#[tokio::test]
async fn disclosure_changes_open_fresh_threads_and_continuations_send_only_the_new_task() {
    let dir = tempfile::tempdir().unwrap();
    let (kernel, agent) = start(
        dir.path(),
        Script::answering((0..4).map(|_| answer("prior answer"))),
    );
    let id = kernel.open(plan(dir.path())).await.unwrap();
    let mut rows = vec![];
    for (i, text) in ["private task", "new audience", "follow up", "fresh task"]
        .iter()
        .enumerate()
    {
        if matches!(i, 1 | 3) {
            // In v8 a purge advances the visibility epoch for every external audience.
            purge(&kernel, kernel.open(chat(dir.path())).await.unwrap()).await;
        }
        rows.push(submit(&kernel, id, text, i as u64 + 1).await);
    }
    {
        let seen = agent.seen.lock().unwrap();
        assert_eq!(seen.loaded, ["session-2"]);
        assert_eq!(seen.new_sessions.len(), 3);
        assert_eq!(seen.prompts.len(), 4);
        for (i, target) in ["session-1", "session-2", "session-2", "session-3"]
            .iter()
            .enumerate()
        {
            disclosure(&rows[i], target, &seen.prompts[i]);
        }
        let prompts: Vec<Value> = seen
            .prompts
            .iter()
            .map(|s| serde_json::from_str(s).unwrap())
            .collect();
        for (i, text) in [(1, "new audience"), (3, "fresh task")] {
            assert_eq!(prompts[i]["goal"]["text"], json!([text]));
            assert_eq!(prompts[i]["owner_quotes"], json!([]));
        }
        assert_eq!(
            prompts[2],
            json!([{"seq":rows[2][0].seq,"text":["follow up"]}])
        );
        assert!(seen.prompts[1..]
            .iter()
            .all(|p| !p.contains("private task") && !p.contains("prior answer")));
    }
    kernel.shutdown().await.unwrap();
}

#[tokio::test]
async fn refused_resume_rebuilds_the_authorized_chat_before_prompting_once() {
    let dir = tempfile::tempdir().unwrap();
    let mut script = Script::answering([answer("old"), answer("previous"), answer("new")]);
    script.refuses_load = true;
    let (kernel, agent) = start(dir.path(), script);
    for independent in [false, true] {
        let id = kernel.open(expert(dir.path())).await.unwrap();
        submit(&kernel, id, "earlier task", 1).await;
        let mut request = input("next task", WhenBusy::Reject);
        request.self_contained = independent;
        let receipt = kernel.submit(id, request.clone()).await.unwrap();
        let rows = through_turn(&mut kernel.watch(id, None), 2).await;
        assert_eq!(kernel.submit(id, request).await.unwrap(), receipt);
        if independent {
            ended(&rows, Outcome::Completed);
            assert_eq!(answers(&rows), ["previous", "new"]);
            let seen = agent.seen.lock().unwrap();
            assert_eq!(seen.loaded, ["session-1", "session-2"]);
            assert_eq!(seen.new_sessions.len(), 3);
            assert_eq!(seen.prompts.len(), 3);
            let fresh = serde_json::from_str::<Value>(&seen.prompts[2]).unwrap();
            assert_eq!(fresh["goal"]["text"], json!(["next task"]));
            assert!(!seen.prompts[2].contains("earlier task"));
            let next: Vec<_> = rows.into_iter().filter(|r| r.turn == 2).collect();
            disclosure(&next, "session-3", &seen.prompts[2]);
        } else {
            assert!(matches!(
                rows.last().unwrap().entry,
                Entry::TurnEnd {
                    outcome: Outcome::Failed(_),
                    ..
                }
            ));
            assert!(!rows
                .iter()
                .any(|r| r.turn == 2 && matches!(r.entry, Entry::Intent(_))));
            assert_eq!(agent.seen.lock().unwrap().prompts.len(), 1);
        }
    }
    kernel.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_withdrawn_source_or_changed_mode_prevents_native_continuation() {
    let dir = tempfile::tempdir().unwrap();
    let (kernel, agent) = start(
        dir.path(),
        Script::answering((0..4).map(|_| answer("done"))),
    );
    let source = kernel.open(plan(dir.path())).await.unwrap();
    let rows = submit(&kernel, source, "withdraw this", 1).await;
    let id = kernel.fork(source, rows.last().unwrap().seq).await.unwrap();
    submit(&kernel, source, "continue", 2).await;
    purge(&kernel, source).await;
    let fresh = submit(&kernel, id, "fresh request", 2).await;
    let changed = kernel.open(expert(dir.path())).await.unwrap();
    let next = submit(&kernel, changed, "change mode", 1).await;
    {
        let seen = agent.seen.lock().unwrap();
        assert_eq!(seen.loaded, ["session-1"]);
        assert_eq!(seen.new_sessions.len(), 3);
        assert!(!seen.prompts[2].contains("withdraw this"));
        disclosure(&fresh, "session-2", &seen.prompts[2]);
        disclosure(&next, "session-3", &seen.prompts[3]);
        assert!(fresh.iter().any(
            |r| matches!(&r.entry,Entry::Intent(i) if i.policy.execution==Execution::AcpReadOnly)
        ));
        assert!(next.iter().any(
            |r| matches!(&r.entry,Entry::Intent(i) if i.policy.execution==Execution::AcpWritable)
        ));
    }
    kernel.shutdown().await.unwrap();
}

fn selected(option: &str) -> v2::RequestPermissionOutcome {
    v2::RequestPermissionOutcome::Selected(v2::SelectedPermissionOutcome::new(option.to_owned()))
}

async fn decide(
    kernel: &Kernel,
    agent: &ScriptedConnector,
    id: SessionId,
    turn: u64,
    decision: Answer,
) -> ([u8; 32], String) {
    kernel
        .submit(id, input("do it", WhenBusy::Reject))
        .await
        .unwrap();
    let (gate, row) = control::approval(&mut kernel.inbox(None)).await;
    assert_eq!((row.session, row.root, row.gate.turn), (id, id, turn));
    let Ask::Approval {
        subject: Some(key),
        description,
        ..
    } = row.gate.ask
    else {
        panic!()
    };
    assert_eq!(
        agent.seen.lock().unwrap().permissions.len(),
        turn as usize - 1
    );
    kernel
        .answer(gate, row.gate.revision, decision.clone())
        .await
        .unwrap();
    let rows = through_turn(&mut kernel.watch(id, None), turn).await;
    ended(
        &rows,
        if decision == Answer::Cancel {
            Outcome::Cancelled
        } else {
            Outcome::Completed
        },
    );
    assert!(rows.iter().any(
        |r| matches!(&r.entry,Entry::Verdict{gate:g,answer,..} if *g==gate && *answer==decision)
    ));
    assert!(matches!(
        kernel.answer(gate, row.gate.revision, Answer::Accept).await,
        Err(Error::Rejected(Rejection::StaleGate))
    ));
    (key, description)
}

fn granted(rows: &[Record]) {
    assert!(!rows.iter().any(|r| matches!(r.entry, Entry::Gate { .. })));
    assert!(rows.iter().any(|r| matches!(
        r.entry,
        Entry::External {
            update: ExternalUpdate::Activity { .. },
            ..
        }
    )));
    assert!(rows.iter().any(|r| matches!(
        r.entry,
        Entry::External {
            update: ExternalUpdate::Decided { allowed: true, .. },
            ..
        }
    )));
}

#[tokio::test]
async fn an_agents_request_waits_for_the_owner_and_the_session_grant_answers_it_again() {
    let dir = tempfile::tempdir().unwrap();
    let outside = dir.path().join("outside.txt");
    let cwd = dir.path().join("workspace");
    std::fs::create_dir(&cwd).unwrap();
    let ask = Asking::about("edit", v2::ToolKind::Edit, &[&outside]);
    let (kernel, agent) = start(
        &cwd,
        Script::answering((0..4).map(|_| Prompted::Ask(vec![ask.clone()]))),
    );
    let id = kernel.open(expert(&cwd)).await.unwrap();
    let mut keys = vec![];
    for (i, decision) in [Answer::Accept, Answer::Decline, Answer::AcceptForSession]
        .into_iter()
        .enumerate()
    {
        let (key, text) = decide(&kernel, &agent, id, i as u64 + 1, decision).await;
        assert!(text.contains("outside.txt"));
        keys.push(key);
    }
    assert!(keys.iter().all(|k| *k == keys[0]));
    let kernel = kernel.reopen(cwd.join("store")).await.unwrap();
    granted(&submit(&kernel, id, "again", 4).await);
    assert_eq!(
        agent.seen.lock().unwrap().permissions,
        [
            selected("option-1"),
            selected("option-2"),
            selected("option-1"),
            selected("option-1")
        ]
    );
    kernel.shutdown().await.unwrap();
}

#[tokio::test]
async fn command_approval_carries_the_command_and_working_directory() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().canonicalize().unwrap();
    let mut asking = Asking::about("run", v2::ToolKind::Execute, &[]);
    asking.request = v2::CommandPermissionSubject::new("ls", cwd.clone()).into();
    let (kernel, _) = start(&cwd, Script::answering([Prompted::Ask(vec![asking])]));
    let id = kernel.open(expert(&cwd)).await.unwrap();
    kernel
        .submit(id, input("do it", WhenBusy::Reject))
        .await
        .unwrap();
    let (gate, row) = control::approval(&mut kernel.inbox(None)).await;
    let Ask::Approval {
        request: Some(request),
        ..
    } = row.gate.ask
    else {
        panic!()
    };
    assert_eq!(request.kind, RequestKind::Command);
    assert_eq!(request.reason, ApprovalReason::AgentRequest);
    assert_eq!(request.body, Some(ApprovalBody::Command("ls".into())));
    assert_eq!(request.paths, [cwd]);
    kernel
        .answer(gate, row.gate.revision, Answer::Accept)
        .await
        .unwrap();
    ended(
        &through_turn(&mut kernel.watch(id, None), 1).await,
        Outcome::Completed,
    );
    kernel.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_session_grant_covers_no_command_that_does_not_say_what_it_runs() {
    let dir = tempfile::tempdir().unwrap();
    let command = Some(json!({"command":"ls"}));
    let script = Script::answering(
        [None, None, Some(json!({})), command.clone(), command]
            .into_iter()
            .map(|input| {
                let fields = v2::ToolCallUpdate::new("run-1")
                    .kind(v2::ToolKind::Execute)
                    .title("Run command".to_owned())
                    .raw_input(input);
                Prompted::Ask(vec![Asking {
                    request: fields.into(),
                    options: every_option(),
                    before: vec![],
                    after: vec![],
                }])
            }),
    );
    let (kernel, agent) = start(dir.path(), script);
    let id = kernel.open(expert(dir.path())).await.unwrap();
    for (turn, decision) in [
        (1, Answer::Accept),
        (2, Answer::Decline),
        (3, Answer::Accept),
    ] {
        kernel
            .submit(id, input("do it", WhenBusy::Reject))
            .await
            .unwrap();
        let (gate, row) = control::approval(&mut kernel.inbox(None)).await;
        assert!(matches!(row.gate.ask, Ask::Approval { subject: None, .. }));
        assert!(matches!(
            kernel
                .answer(gate, row.gate.revision, Answer::AcceptForSession)
                .await,
            Err(Error::Rejected(Rejection::InvalidAnswer))
        ));
        kernel
            .answer(gate, row.gate.revision, decision)
            .await
            .unwrap();
        ended(
            &through_turn(&mut kernel.watch(id, None), turn).await,
            Outcome::Completed,
        );
    }
    let (_, text) = decide(&kernel, &agent, id, 4, Answer::AcceptForSession).await;
    assert!(text.contains("Run command"));
    granted(&submit(&kernel, id, "again", 5).await);
    assert_eq!(
        agent.seen.lock().unwrap().permissions,
        [
            selected("option-1"),
            selected("option-2"),
            selected("option-1"),
            selected("option-1"),
            selected("option-1")
        ]
    );
    kernel.shutdown().await.unwrap();
}

#[tokio::test]
async fn the_owner_cancelling_a_request_cancels_the_agents_turn() {
    let dir = tempfile::tempdir().unwrap();
    let ask = Asking::about("edit", v2::ToolKind::Edit, &[&dir.path().join("file")]);
    let (kernel, agent) = start(dir.path(), Script::answering([Prompted::Ask(vec![ask])]));
    let id = kernel.open(expert(dir.path())).await.unwrap();
    decide(&kernel, &agent, id, 1, Answer::Cancel).await;
    {
        let seen = agent.seen.lock().unwrap();
        assert!(matches!(
            seen.permissions.as_slice(),
            [v2::RequestPermissionOutcome::Cancelled(_)]
        ));
        assert_eq!(seen.cancels, 1);
    }
    assert!(kernel.inbox(None).next().await.unwrap().gates.is_empty());
    assert!(answers(&kernel.watch(id, None).next().await.unwrap().records).is_empty());
    kernel.shutdown().await.unwrap();
}

#[tokio::test]
async fn an_agent_widening_its_mode_leaves_its_attempt_for_the_owner_across_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let (kernel, agent) = start(dir.path(), Script::answering([Prompted::Widen("auto")]));
    let id = kernel.open(plan(dir.path())).await.unwrap();
    kernel
        .submit(id, input("review", WhenBusy::Reject))
        .await
        .unwrap();
    let rows = through_turn(&mut kernel.watch(id, None), 1).await;
    ended(&rows, Outcome::Interrupted);
    assert!(rows.iter().any(|r|matches!(&r.entry,Entry::External{update:ExternalUpdate::Widened{reason},..} if reason.contains("plan") && reason.contains("auto"))));
    assert!(rows.iter().any(|r| matches!(
        r.entry,
        Entry::Outcome {
            result: ToolResult::EffectUnknown,
            ..
        }
    )));
    let inbox = kernel.inbox(None).next().await.unwrap();
    let [(gate, row)] = inbox.gates.as_slice() else {
        panic!("{inbox:?}")
    };
    assert_eq!(row.session, id);
    assert!(matches!(
        row.gate.ask,
        Ask::ConfirmEffect {
            claim: ResourceClaim::Unknown,
            ..
        }
    ));
    let kernel = kernel.reopen(dir.path().join("store")).await.unwrap();
    assert_eq!(kernel.inbox(None).next().await.unwrap().gates, inbox.gates);
    assert_eq!(
        kernel
            .reader
            .read(|db| Ok(db.claims().count()))
            .await
            .unwrap(),
        1
    );
    assert_eq!(agent.seen.lock().unwrap().prompts.len(), 1);
    kernel
        .resolve(*gate, "checked".into(), Resolution::Applied)
        .await
        .unwrap();
    kernel.shutdown().await.unwrap();
}

#[test]
fn a_handoff_from_a_writing_acp_attempt_tells_the_successor_its_effects_are_unknown() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store");
    let ask = Asking::about("edit", v2::ToolKind::Edit, &[&dir.path().join("note")]);
    let (drivers, agent) = peer(dir.path(), Script::answering([Prompted::Ask(vec![ask])]));
    let cut = crash::interrupt(&path, drivers.clone(), expert(dir.path()), |e| {
        matches!(
            e,
            Entry::Gate {
                ask: Ask::Approval { .. },
                ..
            }
        )
    });
    let Entry::Gate { gate: approval, .. } = cut.record.entry else {
        panic!()
    };
    let kernel = crash::reopen(&path, drivers, &cut);
    crash::runtime().block_on(async{
        restart::check_interrupted(&kernel,cut.id,true).await;
        assert!(matches!(kernel.answer(approval,1,Answer::Accept).await,Err(Error::Rejected(Rejection::StaleGate))));
        let rows=kernel.watch(cut.id,None).next().await.unwrap().records;
        assert!(rows.iter().any(|r|matches!(&r.entry,Entry::External{update:ExternalUpdate::Activity{id,..},..} if id=="edit")));
        assert!(rows.iter().any(|r|matches!(r.entry,Entry::Verdict{gate,answer:Answer::Interrupted,..} if gate==approval)));
        let report=kernel.reader.read(move|db|{
            let plan=miumiu_core::render::render(&db.head(cut.id)?.unwrap(),&db.session(cut.id)?.unwrap().window);
            Ok(serde_json::to_string(&plan).unwrap())
        }).await.unwrap();
        assert!(report.contains("Do not retry"));
        assert_eq!(agent.seen.lock().unwrap().prompts.len(),1);
        kernel.shutdown().await.unwrap();
    });
}

#[tokio::test]
async fn widened_plan_quarantine_coexists_with_another_tree_live_and_at_recovery() {
    for interrupt in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store");
        let other = dir.path().join("other");
        let cwd = dir.path().join("plan");
        std::fs::create_dir(&other).unwrap();
        std::fs::create_dir(&cwd).unwrap();
        let (drivers, agent) = peer(
            dir.path(),
            Script::answering([
                Prompted::Widen("auto"),
                Prompted::Widen("auto"),
                answer("safe now"),
            ]),
        );
        // Cut just before settlement, after the mode change is durable.
        let store = FaultStore {
            inner: mmdb::Store::create(&path).unwrap(),
            fail: Box::new(move |batch| {
                interrupt
                    && batch.iter().flat_map(|c| c.gates.values()).any(|gate| {
                        matches!(
                            gate.ask,
                            Ask::ConfirmEffect {
                                claim: ResourceClaim::Unknown,
                                ..
                            }
                        )
                    })
            }),
            after_write: false,
        };
        let kernel = Kernel::start(store, drivers).unwrap();
        let held = kernel.open(expert(&other)).await.unwrap();
        kernel
            .submit(held, input("work", WhenBusy::Reject))
            .await
            .unwrap();
        ended(
            &through_turn(&mut kernel.watch(held, None), 1).await,
            Outcome::Interrupted,
        );
        let widened = kernel.open(plan(&cwd)).await.unwrap();
        kernel
            .submit(widened, input("plan", WhenBusy::Reject))
            .await
            .unwrap();
        if interrupt {
            tokio::time::timeout(
                std::time::Duration::from_secs(10),
                kernel.supervisor.root.cancelled(),
            )
            .await
            .unwrap();
        } else {
            ended(
                &through_turn(&mut kernel.watch(widened, None), 1).await,
                Outcome::Interrupted,
            );
        }
        let kernel = kernel.reopen(path.clone()).await.unwrap();
        let inbox = kernel.inbox(None).next().await.unwrap();
        assert_eq!(inbox.gates.len(), 2);
        let gate = |id| {
            inbox
                .gates
                .iter()
                .find(|(_, row)| row.session == id)
                .unwrap()
                .0
        };
        assert_eq!(
            kernel
                .reader
                .read(|db| Ok(db.claims().count()))
                .await
                .unwrap(),
            2
        );
        kernel
            .resolve(gate(held), "checked".into(), Resolution::Applied)
            .await
            .unwrap();
        let kernel = kernel.reopen(path).await.unwrap();
        let writer = kernel.open(expert(&cwd)).await.unwrap();
        kernel
            .submit(writer, input("blocked", WhenBusy::Reject))
            .await
            .unwrap();
        let rows = through_turn(&mut kernel.watch(writer, None), 1).await;
        assert!(!rows.iter().any(|r| matches!(r.entry, Entry::Intent(_))));
        assert_eq!(agent.seen.lock().unwrap().prompts.len(), 2);
        kernel
            .resolve(gate(widened), "checked".into(), Resolution::Applied)
            .await
            .unwrap();
        assert_eq!(
            answers(&submit(&kernel, writer, "retry", 2).await),
            ["safe now"]
        );
        kernel.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn absent_requires_consent_before_a_new_writable_prompt_is_sent() {
    let dir = tempfile::tempdir().unwrap();
    let (kernel, agent) = start(
        dir.path(),
        Script::answering([Prompted::Widen("auto"), answer("done")]),
    );
    let id = kernel.open(expert(dir.path())).await.unwrap();
    kernel
        .submit(id, input("work", WhenBusy::Reject))
        .await
        .unwrap();
    ended(
        &through_turn(&mut kernel.watch(id, None), 1).await,
        Outcome::Interrupted,
    );
    let (gate, _) = control::approval(&mut kernel.inbox(None)).await;
    kernel
        .resolve(gate, "no effect".into(), Resolution::Absent)
        .await
        .unwrap();
    let kernel = kernel.reopen(dir.path().join("store")).await.unwrap();
    kernel
        .submit(id, input("try differently", WhenBusy::Reject))
        .await
        .unwrap();
    let (gate, row) = control::approval(&mut kernel.inbox(None)).await;
    assert!(
        matches!(row.gate.ask, Ask::Approval { description, .. } if description.contains("try differently"))
    );
    assert_eq!(agent.seen.lock().unwrap().prompts.len(), 1);
    kernel
        .answer(gate, row.gate.revision, Answer::Accept)
        .await
        .unwrap();
    let records = through_turn(&mut kernel.watch(id, None), 2).await;
    ended(&records, Outcome::Completed);
    assert_eq!(answers(&records), ["done"]);
    assert_eq!(agent.seen.lock().unwrap().prompts.len(), 2);
    kernel.shutdown().await.unwrap();
}

async fn concurrent_approvals(
    inbox: &mut Inbox,
    root: SessionId,
    count: usize,
) -> std::collections::BTreeMap<[u8; 32], Vec<GateId>> {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        let mut groups = std::collections::BTreeMap::new();
        let mut seen = 0;
        while seen < count {
            for (gate, row) in inbox.next().await.unwrap().gates {
                assert_eq!(row.root, root);
                assert!(row.gate.answer.is_none());
                let Ask::Approval {
                    subject: Some(key), ..
                } = row.gate.ask
                else {
                    panic!()
                };
                groups.entry(key).or_insert_with(Vec::new).push(gate);
                seen += 1;
            }
        }
        groups
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn session_grant_wakes_matching_concurrent_requests_in_one_commit() {
    use miumiu_core::entry::Actor;
    use tokio::time::{timeout, Duration};

    let dir = tempfile::tempdir().unwrap();
    let ask = Asking::about("edit", v2::ToolKind::Edit, &[&dir.path().join("note")]);
    let different = Asking::about("other", v2::ToolKind::Edit, &[&dir.path().join("other")]);
    let (kernel, agent) = start(
        dir.path(),
        Script::answering([
            Prompted::AskTogether(vec![ask.clone(), ask.clone(), different]),
            Prompted::Ask(vec![ask]),
        ]),
    );
    let id = kernel.open(expert(dir.path())).await.unwrap();
    kernel
        .submit(id, input("edit", WhenBusy::Reject))
        .await
        .unwrap();
    let mut inbox = kernel.inbox(None);
    let groups = concurrent_approvals(&mut inbox, id, 3).await;
    let [clicked, sibling] = groups.values().find(|g| g.len() == 2).unwrap()[..] else {
        unreachable!()
    };
    let third = groups.values().find(|g| g.len() == 1).unwrap()[0];
    kernel
        .answer(clicked, 1, Answer::AcceptForSession)
        .await
        .unwrap();
    let changes = inbox.current().await.unwrap().gates;
    assert_eq!(changes.len(), 2);
    assert_eq!(changes[0].1.cursor, changes[1].1.cursor);
    let open = kernel.inbox(None).next().await.unwrap().gates;
    assert_eq!(open.len(), 1);
    assert_eq!(open[0].0, third);
    timeout(Duration::from_secs(10), async {
        while agent.seen.lock().unwrap().permissions.len() < 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        agent.seen.lock().unwrap().permissions,
        [selected("option-1"), selected("option-1")]
    );
    kernel.answer(third, 1, Answer::Accept).await.unwrap();
    let rows = through_turn(&mut kernel.watch(id, None), 1).await;
    ended(&rows, Outcome::Completed);
    let verdicts: Vec<_> = rows
        .iter()
        .filter_map(|r| match &r.entry {
            Entry::Verdict { gate, answer, by } => Some((*gate, answer, by)),
            _ => None,
        })
        .collect();
    assert_eq!(
        verdicts,
        [
            (clicked, &Answer::AcceptForSession, &Actor::Owner),
            (sibling, &Answer::Accept, &Actor::Kernel),
            (third, &Answer::Accept, &Actor::Owner),
        ]
    );
    let kernel = kernel.reopen(dir.path().join("store")).await.unwrap();
    granted(&submit(&kernel, id, "again", 2).await);
    kernel.shutdown().await.unwrap();
}

#[tokio::test]
async fn external_child_settles_both_requests_and_grants_only_on_root() {
    use crate::llm::providers::mock::MockStreamEvent as Mock;
    let dir = tempfile::tempdir().unwrap();
    let ask = Asking::about("edit", v2::ToolKind::Edit, &[&dir.path().join("note")]);
    let (mut drivers, agent) = peer(
        dir.path(),
        Script::answering([Prompted::AskTogether(vec![ask.clone(), ask])]),
    );
    drivers.tools = Arc::new(children::Family::default());
    drivers.model = Arc::new(MockModel::from_stream_turns([
        vec![Mock::tool_call(
            "child",
            "delegate",
            json!({"task":"edit","harness":"peer"}),
        )],
        vec![Mock::text("done")],
    ]));
    let kernel = Kernel::start(
        mmdb::Store::create(dir.path().join("store")).unwrap(),
        drivers,
    )
    .unwrap();
    let root = kernel.open(control::required(dir.path())).await.unwrap();
    kernel
        .submit(root, input("edit", WhenBusy::Reject))
        .await
        .unwrap();
    let mut inbox = kernel.inbox(None);
    let groups = concurrent_approvals(&mut inbox, root, 2).await;
    let (subject, gates) = groups.into_iter().next().unwrap();
    assert_eq!(gates.len(), 2);
    kernel
        .answer(gates[0], 1, Answer::AcceptForSession)
        .await
        .unwrap();
    let changes = inbox.current().await.unwrap().gates;
    assert_eq!(changes.len(), 2);
    let child = changes[0].1.session;
    assert_ne!(child, root);
    assert_eq!(changes[1].1.session, child);
    assert_eq!(changes[0].1.cursor, changes[1].1.cursor);
    ended(
        &through_turn(&mut kernel.watch(root, None), 1).await,
        Outcome::Completed,
    );
    assert_eq!(
        agent.seen.lock().unwrap().permissions,
        [selected("option-1"), selected("option-1")]
    );
    kernel
        .reader
        .read(move |db| {
            assert!(db.session(root)?.unwrap().state.grants.contains(&subject));
            assert!(!db.session(child)?.unwrap().state.grants.contains(&subject));
            Ok(())
        })
        .await
        .unwrap();
    kernel.shutdown().await.unwrap();
}

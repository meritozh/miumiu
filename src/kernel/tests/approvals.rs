use super::*;
use crate::{
    llm::providers::mock::MockStreamEvent as Mock,
    tools::{
        host::SnapshotHost,
        implementations::{file_tools::file_tools, shell_tools::shell_tool},
        registry::ToolRegistry,
        sandbox::Sandbox,
    },
};
use control::{approval, required};
use miumiu_core::{
    entry::{Actor, ApprovalBody, ApprovalReason, Ask, Outcome, ToolResult},
    permission::{Asked, InteractionMode, RequestKind, RuntimeMode},
    FeatureScopeId,
};
use serde_json::json;
use std::fs;

mod permission;

pub(super) fn workspace(cwd: &Path, model: MockModel) -> Drivers {
    let sandbox = Sandbox::new(cwd.to_owned(), Default::default()).unwrap();
    let registry = ToolRegistry::new();
    let scope = FeatureScopeId::new(1);
    let _registrations: Vec<_> = file_tools(sandbox.clone())
        .into_iter()
        .chain([shell_tool(sandbox.clone())])
        .map(|tool| registry.register_scoped(scope, tool).unwrap())
        .collect();
    let host = SnapshotHost::new(
        sandbox.root().to_owned(),
        registry.snapshot(scope, &standard_snapshot()),
    );
    Drivers {
        tools: Arc::new(host),
        ..drivers(cwd, model)
    }
}

async fn start(root: &Path, model: MockModel, mut open: OpenSession) -> (Kernel, SessionId) {
    fs::create_dir_all(&open.cwd).unwrap();
    open.cwd = open.cwd.canonicalize().unwrap();
    let kernel = Kernel::start(
        mmdb::Store::create(root.join("store")).unwrap(),
        workspace(&open.cwd, model),
    )
    .unwrap();
    let id = kernel.open(open).await.unwrap();
    (kernel, id)
}

fn write() -> Mock {
    Mock::tool_call(
        "write-note",
        "write",
        json!({"path":"note.txt","content":"approved"}),
    )
}

fn append() -> Mock {
    Mock::tool_call("append", "shell", json!({"command":"printf x >> log.txt"}))
}

fn subject(ask: &Ask, tool: &str) -> [u8; 32] {
    let Ask::Approval {
        description,
        subject: Some(key),
        ..
    } = ask
    else {
        panic!("missing approval subject: {ask:?}")
    };
    assert!(description.starts_with(tool), "{description}");
    *key
}

async fn submit(kernel: &Kernel, id: SessionId) {
    kernel
        .submit(id, input("work", WhenBusy::Reject))
        .await
        .unwrap();
}

#[tokio::test]
async fn an_approval_takes_each_decision() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().join("workspace");
    let model = MockModel::from_stream_turns([
        vec![append()],
        vec![append()],
        vec![append()],
        vec![write()],
    ]);
    let (kernel, id) = start(dir.path(), model.clone(), required(&cwd)).await;
    let mut inbox = kernel.inbox(None);
    submit(&kernel, id).await;
    let mut expected = vec![];
    for answer in [
        Answer::Decline,
        Answer::Accept,
        Answer::AcceptForSession,
        Answer::Cancel,
    ] {
        let (gate, row) = approval(&mut inbox).await;
        let Ask::Approval {
            request: Some(request),
            ..
        } = &row.gate.ask
        else {
            panic!()
        };
        assert_eq!(request.reason, ApprovalReason::Policy);
        let (kind, tool, args) = if answer == Answer::Cancel {
            (
                RequestKind::FileChange,
                "write",
                json!({"path":"note.txt","content":"approved"}),
            )
        } else {
            (
                RequestKind::Command,
                "shell",
                json!({"command":"printf x >> log.txt"}),
            )
        };
        assert_eq!(request.kind, kind);
        assert_eq!(request.action, tool);
        assert_eq!(request.body, Some(ApprovalBody::Input(args.to_string())));
        subject(&row.gate.ask, tool);
        kernel
            .answer(gate, row.gate.revision, answer.clone())
            .await
            .unwrap();
        expected.push((gate, answer));
    }
    let records = through_turn(&mut kernel.watch(id, None), 1).await;
    let verdicts = records
        .into_iter()
        .filter_map(|r| match r.entry {
            Entry::Verdict {
                gate,
                answer,
                by: Actor::Owner,
            } => Some((gate, answer)),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(verdicts, expected);
    assert!(model.requests()[1]
        .messages
        .last()
        .unwrap()
        .text_estimate()
        .contains("declined"));
    assert_eq!(fs::read_to_string(cwd.join("log.txt")).unwrap(), "xx");
    assert!(!cwd.join("note.txt").exists());
    assert!(kernel.inbox(None).next().await.unwrap().gates.is_empty());
    let preview = kernel.purge(id, None).await.unwrap();
    kernel.purge(id, Some(preview.digest)).await.unwrap();
    assert!(matches!(
        kernel.answer(expected[2].0, 1, Answer::Accept).await,
        Err(Error::Rejected(Rejection::StaleGate))
    ));
    kernel.shutdown().await.unwrap();
}

#[tokio::test]
async fn an_approval_required_turn_writes_once_the_owner_accepts() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().join("workspace");
    let model = MockModel::from_stream_turns([vec![write()], vec![Mock::text("written")]]);
    let (kernel, id) = start(dir.path(), model, required(&cwd)).await;
    submit(&kernel, id).await;
    let (gate, row) = approval(&mut kernel.inbox(None)).await;
    let key = subject(&row.gate.ask, "write");
    let note = cwd.join("note.txt");
    assert!(!note.exists());
    kernel
        .answer(gate, row.gate.revision, Answer::Accept)
        .await
        .unwrap();
    let records = through_turn(&mut kernel.watch(id, None), 1).await;
    let intents: Vec<_> = records
        .iter()
        .filter_map(|r| match &r.entry {
            Entry::Intent(i) => Some(i),
            _ => None,
        })
        .collect();
    assert_eq!(intents.len(), 1);
    assert_eq!(intents[0].policy.subject(), key);
    assert_ne!(intents[0].policy.args_digest, key);
    assert_eq!(fs::read_to_string(note).unwrap(), "approved");
    assert!(matches!(
        records.last().unwrap().entry,
        Entry::TurnEnd {
            outcome: Outcome::Completed,
            ..
        }
    ));
    kernel.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_command_accepted_for_the_session_runs_again_without_asking() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().join("workspace");
    let model = MockModel::from_stream_turns(
        (0..3).flat_map(|_| [vec![append()], vec![Mock::text("done")]]),
    );
    let (kernel, id) = start(dir.path(), model.clone(), required(&cwd)).await;
    let mut watch = kernel.watch(id, None);
    submit(&kernel, id).await;
    let (gate, row) = approval(&mut kernel.inbox(None)).await;
    let original = subject(&row.gate.ask, "shell");
    kernel
        .answer(gate, row.gate.revision, Answer::AcceptForSession)
        .await
        .unwrap();
    through_turn(&mut watch, 1).await;
    submit(&kernel, id).await;
    let second = through_turn(&mut watch, 2).await;
    assert!(!second.iter().any(|r| matches!(r.entry, Entry::Gate { .. })));
    assert_eq!(fs::read_to_string(cwd.join("log.txt")).unwrap(), "xx");
    kernel.shutdown().await.unwrap();

    // SnapshotHost binds one canonical workspace. Open a new head over the same store.
    let sub = cwd.join("sub");
    fs::create_dir(&sub).unwrap();
    let sub = sub.canonicalize().unwrap();
    let kernel = Kernel::start(
        mmdb::Store::open(dir.path().join("store")).unwrap(),
        workspace(&sub, model),
    )
    .unwrap();
    let other = kernel.open(required(&sub)).await.unwrap();
    submit(&kernel, other).await;
    let (gate, row) = approval(&mut kernel.inbox(None)).await;
    assert_ne!(subject(&row.gate.ask, "shell"), original);
    kernel
        .answer(gate, row.gate.revision, Answer::Decline)
        .await
        .unwrap();
    through_turn(&mut kernel.watch(other, None), 1).await;
    assert!(!sub.join("log.txt").exists());
    kernel.shutdown().await.unwrap();
}

#[tokio::test]
async fn cancelling_an_approval_stops_its_turn() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().join("workspace");
    let model = MockModel::from_stream_turns([vec![write()]]);
    let (kernel, id) = start(dir.path(), model.clone(), required(&cwd)).await;
    submit(&kernel, id).await;
    let (gate, row) = approval(&mut kernel.inbox(None)).await;
    kernel
        .answer(gate, row.gate.revision, Answer::Cancel)
        .await
        .unwrap();
    let records = through_turn(&mut kernel.watch(id, None), 1).await;
    assert!(records.iter().any(|r| matches!(r.entry,Entry::Verdict{gate:g,answer:Answer::Cancel,by:Actor::Owner} if g == gate)));
    assert!(matches!(
        records.last().unwrap().entry,
        Entry::TurnEnd {
            outcome: Outcome::Cancelled,
            ..
        }
    ));
    assert!(!records.iter().any(|r| matches!(r.entry, Entry::Intent(_))));
    assert!(!cwd.join("note.txt").exists());
    assert_eq!(model.request_count(), 1);
    kernel.shutdown().await.unwrap();
}

#[tokio::test]
async fn an_auto_accept_edits_turn_edits_at_once_and_asks_before_a_command() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().join("workspace");
    let mut open = chat(&cwd);
    open.mode.runtime = RuntimeMode::AutoAcceptEdits;
    let model =
        MockModel::from_stream_turns([vec![write()], vec![append()], vec![Mock::text("declined")]]);
    let (kernel, id) = start(dir.path(), model, open).await;
    submit(&kernel, id).await;
    let (gate, row) = approval(&mut kernel.inbox(None)).await;
    subject(&row.gate.ask, "shell");
    assert_eq!(
        fs::read_to_string(cwd.join("note.txt")).unwrap(),
        "approved"
    );
    assert!(!cwd.join("log.txt").exists());
    kernel
        .answer(gate, row.gate.revision, Answer::Decline)
        .await
        .unwrap();
    let records = through_turn(&mut kernel.watch(id, None), 1).await;
    assert_eq!(
        records
            .iter()
            .filter(|r| matches!(r.entry, Entry::Gate { .. }))
            .count(),
        1
    );
    assert!(records.iter().any(|r| matches!(
        r.entry,
        Entry::Outcome {
            attempt: 0,
            result: ToolResult::Err(_),
            ..
        }
    )));
    assert!(matches!(
        records.last().unwrap().entry,
        Entry::TurnEnd {
            outcome: Outcome::Completed,
            ..
        }
    ));
    assert!(!cwd.join("log.txt").exists());
    kernel.shutdown().await.unwrap();
}

fn plan(cwd: &Path) -> OpenSession {
    let mut open = chat(cwd);
    open.mode.interaction = InteractionMode::Plan;
    open
}

#[tokio::test]
async fn a_plan_turn_sees_no_tool_that_would_ask() {
    let dir = tempfile::tempdir().unwrap();
    let model = MockModel::from_stream_turns([vec![Mock::text("looked")]]);
    let (kernel, id) = start(
        dir.path(),
        model.clone(),
        plan(&dir.path().join("workspace")),
    )
    .await;
    submit(&kernel, id).await;
    through_turn(&mut kernel.watch(id, None), 1).await;
    let requests = model.requests();
    let seen: Vec<_> = requests[0].tools.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(seen, ["glob", "grep", "read"]);
    kernel.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_plan_turn_reads_a_directory_it_names() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().join("notes");
    let model = MockModel::from_stream_turns([
        vec![Mock::tool_call("read", "read", json!({"path":"todo.txt"}))],
        vec![Mock::text("noted")],
    ]);
    let (kernel, id) = start(dir.path(), model.clone(), plan(&cwd)).await;
    fs::write(cwd.join("todo.txt"), "water the plants").unwrap();
    submit(&kernel, id).await;
    let records = through_turn(&mut kernel.watch(id, None), 1).await;
    assert!(matches!(
        records.last().unwrap().entry,
        Entry::TurnEnd {
            outcome: Outcome::Completed,
            ..
        }
    ));
    assert!(model.requests()[1]
        .messages
        .last()
        .unwrap()
        .text_estimate()
        .contains("water the plants"));
    kernel.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_chat_turn_asks_for_its_sessions_modes() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().canonicalize().unwrap();
    let model = MockModel::from_stream_turns([vec![Mock::text("one")], vec![Mock::text("two")]]);
    let kernel = Kernel::start(
        mmdb::Store::create(dir.path().join("store")).unwrap(),
        workspace(&cwd, model.clone()),
    )
    .unwrap();
    // Mode selection is resolved before open. A different effective mode needs a new head.
    let settings = Asked {
        runtime: Some(RuntimeMode::ApprovalRequired),
        interaction: Some(InteractionMode::Plan),
    };
    for requested in [
        settings,
        Asked {
            runtime: Some(RuntimeMode::AutoAcceptEdits),
            ..settings
        },
    ] {
        let mut open = chat(&cwd);
        open.mode = permission::builtin(requested);
        let id = kernel.open(open).await.unwrap();
        submit(&kernel, id).await;
        through_turn(&mut kernel.watch(id, None), 1).await;
        let head = kernel.watch(id, None).next().await.unwrap().head.unwrap();
        assert_eq!(
            head.spec.mode_ceiling,
            EffectiveMode {
                runtime: requested.runtime.unwrap(),
                interaction: InteractionMode::Plan,
                requested: requested.runtime,
                fallback: false
            }
        );
    }
    assert!(model
        .requests()
        .iter()
        .all(|r| !r.tools.iter().any(|t| t.name == "write")));
    kernel.shutdown().await.unwrap();
}

#[tokio::test]
async fn decline_reasons_reach_the_model_and_zoom_redacts_sensitive_evidence() {
    use crate::kernel::memory::{Distillation, DistilledChange, ModelMemory};
    use miumiu_core::{alignment::FactClass, memory::SENSITIVE_ITEM_WITHHELD};

    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().join("workspace");
    let model =
        MockModel::from_stream_turns([vec![write()], vec![append()], vec![Mock::text("ok")]]);
    let mut open = required(&cwd);
    open.disclose_memory = true;
    let (kernel, id) = start(dir.path(), model.clone(), open).await;
    let mut inbox = kernel.inbox(None);
    submit(&kernel, id).await;
    let reasons = ["keep the workspace read only", "password=secret-value"];
    for reason in reasons {
        let (gate, row) = approval(&mut inbox).await;
        kernel
            .answer(
                gate,
                row.gate.revision,
                Answer::DeclineWithReason(reason.into()),
            )
            .await
            .unwrap();
    }
    let records = through_turn(&mut kernel.watch(id, None), 1).await;
    let expected = format!("the owner declined this tool call: {}", reasons[0]);
    assert!(records.iter().any(|r| matches!(&r.entry, Entry::Outcome { result: ToolResult::Err(output), .. } if output.text() == expected)));
    assert!(model.requests()[1]
        .messages
        .last()
        .unwrap()
        .text_estimate()
        .contains(&expected));
    let changes = records
        .iter()
        .filter(|r| {
            matches!(
                r.entry,
                Entry::Verdict {
                    by: Actor::Owner,
                    answer: Answer::DeclineWithReason(_),
                    ..
                }
            )
        })
        .map(|r| DistilledChange::Add {
            class: FactClass::Feedback,
            text: format!("review change {}", r.seq),
            sources: vec![r.seq],
        })
        .collect();
    let facts = kernel
        .distill(Distillation {
            session: id,
            from: 0,
            through: records.last().unwrap().seq,
            changes,
        })
        .await
        .unwrap()
        .changed;
    assert_eq!(facts.len(), 2);
    let head = kernel.head(id).await.unwrap().head;
    let memory =
        ModelMemory::for_turn(&kernel.reader, &kernel.writer, &head.spec, None, 1).unwrap();
    let visible = memory.zoom(facts[0], None).await.unwrap();
    assert!(visible.contains("Owner decline reason") && visible.ends_with(reasons[0]));
    assert!(memory
        .zoom(facts[1], None)
        .await
        .unwrap()
        .ends_with(SENSITIVE_ITEM_WITHHELD));
    kernel.shutdown().await.unwrap();
}

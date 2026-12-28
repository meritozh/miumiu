//! Delegation through the builtin loop, a scoped snapshot and the tree actor.
use super::*;
use crate::{
    llm::providers::mock::MockStreamEvent as Mock,
    tools::{
        host::SnapshotHost,
        implementations::{file_tools::file_tools, shell_tools::shell_tool},
        registry::ToolRegistry,
        sandbox::Sandbox,
        types::{Tool, ToolHandler, ToolInvocationContext},
    },
};
use control::{approval, required};
use miumiu_core::{
    model::{ModelMessage, ModelRequest, UserContent},
    entry::{Ask, ContextKind, ModelItem, Outcome, ToolResult},
    permission::InteractionMode,
    profiles::{ORCHESTRATION_DELEGATE, WORKSPACE_READ},
    session::{BlobRef, CallId},
    FeatureId, FeatureScopeId,
};
use serde_json::{json, Value};
use std::fs;

struct Delegate;

#[async_trait::async_trait]
impl ToolHandler for Delegate {
    async fn execute(&self, _: &Value, _: &ToolInvocationContext) -> anyhow::Result<Value> {
        panic!("only the tree may dispatch a child")
    }
}

fn workspace(open: &OpenSession, model: MockModel) -> Drivers {
    let registry = ToolRegistry::new();
    let scope = FeatureScopeId::new(1);
    let sandbox = Sandbox::new(open.cwd.clone(), Default::default()).unwrap();
    let delegate = Tool {
        name: "delegate".into(),
        description: "Delegate one task".into(),
        input_schema: json!({"type":"object"}),
        output_schema: json!({}),
        feature: FeatureId::new(ORCHESTRATION_DELEGATE).unwrap(),
        effect: ToolEffectContract::non_idempotent_write()
            .with_approval(miumiu_core::tool::ApprovalClass::Child),
        distillable: false,
        handler: Arc::new(Delegate),
    };
    let _registrations: Vec<_> = file_tools(sandbox.clone())
        .into_iter()
        .chain([shell_tool(sandbox), delegate])
        .map(|tool| registry.register_scoped(scope, tool).unwrap())
        .collect();
    Drivers {
        tools: Arc::new(SnapshotHost::new(
            open.cwd.clone(),
            registry.snapshot(scope, &open.features),
        )),
        ..drivers(&open.cwd, model)
    }
}

async fn start(
    mut open: OpenSession,
    turns: impl IntoIterator<Item = Vec<Mock>>,
) -> (Kernel, SessionId, MockModel) {
    let store = mmdb::Store::create(open.cwd.join("store")).unwrap();
    open.cwd.push("workspace");
    fs::create_dir(&open.cwd).unwrap();
    open.cwd = open.cwd.canonicalize().unwrap();
    let model = MockModel::from_stream_turns(turns);
    let kernel = Kernel::start(store, workspace(&open, model.clone())).unwrap();
    let id = kernel.open(open).await.unwrap();
    (kernel, id, model)
}

fn delegate() -> Mock {
    Mock::tool_call("dispatch", "delegate", json!({"task":"read note"}))
}

fn write(name: &str) -> Mock {
    Mock::tool_call(name, "write", json!({"path":name,"content":"written"}))
}

fn done() -> Vec<Mock> {
    vec![Mock::text("parent done")]
}

pub(super) fn child(rows: &[Record]) -> (SessionId, CallId) {
    let mut children = rows.iter().filter_map(|r| match r.entry {
        Entry::Child { session, call, .. } => Some((session, call)),
        _ => None,
    });
    let pair = children.next().expect("missing child");
    assert!(children.next().is_none());
    pair
}

pub(super) fn ended(rows: &[Record], expected: Outcome) {
    assert!(
        matches!(&rows.last().unwrap().entry, Entry::TurnEnd {outcome,..} if *outcome == expected),
        "{rows:?}"
    );
}

async fn run(kernel: &Kernel, id: SessionId) -> Vec<Record> {
    kernel
        .submit(id, input("go", WhenBusy::Reject))
        .await
        .unwrap();
    let rows = through_turn(&mut kernel.watch(id, None), 1).await;
    ended(&rows, Outcome::Completed);
    rows
}

fn result(request: &ModelRequest, id: &str, failed: bool) -> String {
    request
        .messages
        .iter()
        .rev()
        .find_map(|m| {
            let ModelMessage::User { content } = m else {
                return None;
            };
            match content.as_slice() {
                [UserContent::ToolResult {
                    id: key, is_error, ..
                }] if key == id => {
                    assert_eq!(*is_error, failed);
                    Some(m.text_estimate())
                }
                _ => None,
            }
        })
        .expect("tool result")
}

#[tokio::test]
async fn a_child_call_runs_once_in_a_session_of_its_own() {
    let dir = tempfile::tempdir().unwrap();
    let (kernel, root, model) = start(
        chat(dir.path()),
        [vec![delegate()], vec![Mock::text("answer")], done()],
    )
    .await;
    let request = input("go", WhenBusy::Reject);
    let receipt = kernel.submit(root, request.clone()).await.unwrap();
    let rows = through_turn(&mut kernel.watch(root, None), 1).await;
    let (id, call) = child(&rows);
    assert_ne!(id, root);
    let page = kernel.watch(id, None).next().await.unwrap();
    let spec = page.head.unwrap().spec;
    assert_eq!(spec.kind, SessionKind::Child { parent: root, call });
    assert_eq!(spec.session_root, root);
    ended(&page.records, Outcome::Completed);
    assert!(matches!(
        kernel.submit(id, input("new chat", WhenBusy::Reject)).await,
        Err(Error::Rejected(Rejection::Denied))
    ));
    assert_eq!(kernel.submit(root, request).await.unwrap(), receipt);
    assert_eq!(kernel.watch(root, None).next().await.unwrap().records, rows);
    assert_eq!(model.request_count(), 3);
    kernel.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_delegate_call_runs_its_task_as_a_child_call() {
    let dir = tempfile::tempdir().unwrap();
    let mut open = chat(dir.path());
    open.mode.interaction = InteractionMode::Plan;
    let read = Mock::tool_call("lookup", "read", json!({"path":"note"}));
    let (kernel, root, model) = start(
        open,
        [
            vec![delegate()],
            vec![read],
            vec![Mock::text("found it")],
            done(),
        ],
    )
    .await;
    fs::write(dir.path().join("workspace/note"), "read me").unwrap();
    let rows = run(&kernel, root).await;
    let (id, call) = child(&rows);
    assert!(rows.iter().any(|r| matches!(&r.entry, Entry::Model{items,..} if matches!(&items[..], [ModelItem::ToolCall{call:c,..}] if *c == call))));
    let page = kernel.watch(id, None).next().await.unwrap();
    assert_eq!(
        page.head.unwrap().spec.mode_ceiling.interaction,
        InteractionMode::Plan
    );
    assert!(
        matches!(&page.records[0].entry, Entry::Input {author:Author::ChildBrief,parts,..} if parts == &[Part::Text("read note".into())])
    );
    let requests = model.requests();
    assert_eq!(requests.len(), 4);
    assert_eq!(requests[1].messages[0].text_estimate(), "read note");
    assert!(result(&requests[2], "lookup", false).contains("read me"));
    assert_eq!(result(&requests[3], "dispatch", false), "found it");
    kernel.shutdown().await.unwrap();
}

#[tokio::test]
async fn runtime_profile_delegate_runs_without_work() {
    let dir = tempfile::tempdir().unwrap();
    let mut open = chat(dir.path());
    let features = standard_snapshot()
        .attenuate("reader", &[WORKSPACE_READ, ORCHESTRATION_DELEGATE])
        .unwrap();
    open.features = features.clone();
    let plan = Mock::tool_call(
        "dispatch",
        "delegate",
        json!({"task":"read the plan","plan":true}),
    );
    let (kernel, root, model) =
        start(open, [vec![plan], vec![Mock::text("checked")], done()]).await;
    let rows = run(&kernel, root).await;
    let spec = kernel
        .watch(child(&rows).0, None)
        .next()
        .await
        .unwrap()
        .head
        .unwrap()
        .spec;
    assert_eq!(
        spec.features,
        features.attenuate("child", &[WORKSPACE_READ]).unwrap()
    );
    assert_eq!(spec.mode_ceiling.interaction, InteractionMode::Plan);
    let requests = model.requests();
    assert!(requests[0].tools.iter().any(|t| t.name == "delegate"));
    assert!(requests[1].tools.iter().any(|t| t.name == "read"));
    assert!(requests[1]
        .tools
        .iter()
        .all(|t| !matches!(t.name.as_str(), "write" | "delegate" | "shell")));
    assert_eq!(result(&requests[2], "dispatch", false), "checked");
    kernel.shutdown().await.unwrap();
}

#[tokio::test]
async fn delegate_keeps_the_effects_of_a_failed_child() {
    for wrote in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let mut turns = vec![vec![delegate()]];
        if wrote {
            turns.push(vec![write("partial")]);
        }
        turns.extend([vec![Mock::final_response_with_default_usage()], done()]);
        let (kernel, root, model) = start(chat(dir.path()), turns).await;
        let rows = run(&kernel, root).await;
        let page = kernel.watch(child(&rows).0, None).next().await.unwrap();
        assert!(matches!(
            &page.records.last().unwrap().entry,
            Entry::TurnEnd {
                outcome: Outcome::Failed(_),
                ..
            }
        ));
        assert_eq!(
            page.records
                .iter()
                .filter(|r| matches!(
                    r.entry,
                    Entry::Outcome {
                        result: ToolResult::Ok(_),
                        ..
                    }
                ))
                .count(),
            usize::from(wrote)
        );
        let note = dir.path().join("workspace/partial");
        assert_eq!(note.exists(), wrote);
        if wrote {
            assert_eq!(fs::read_to_string(note).unwrap(), "written");
        }
        assert!(result(model.requests().last().unwrap(), "dispatch", true).contains("no answer"));
        assert!(kernel.inbox(None).next().await.unwrap().gates.is_empty());
        kernel.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn delegate_reports_routing_refusals_without_running_the_child() {
    let dir = tempfile::tempdir().unwrap();
    let calls = [
        json!({"task":"go","harness":"unknown"}),
        json!({"task":"go","runtimeMode":"full-access"}),
        json!({"task":"go","harness":"local","runtimeMode":"full-access"}),
    ]
    .into_iter()
    .enumerate()
    .map(|(i, args)| Mock::tool_call(i.to_string(), "delegate", args))
    .collect();
    let (kernel, root, model) = start(required(dir.path()), [calls, done()]).await;
    let rows = run(&kernel, root).await;
    assert!(!rows
        .iter()
        .any(|r| matches!(r.entry, Entry::Child { .. } | Entry::Intent(_))));
    let requests = model.requests();
    assert_eq!(requests.len(), 2);
    assert!(result(&requests[1], "0", true).contains("unknown agent profile"));
    for id in ["1", "2"] {
        assert!(result(&requests[1], id, true).contains("exceeds the parent mode"));
    }
    kernel.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_child_call_runs_within_its_parents_mode() {
    let dir = tempfile::tempdir().unwrap();
    let open = required(dir.path());
    let ceiling = open.mode;
    let wider = Mock::tool_call(
        "wide",
        "delegate",
        json!({"task":"write","runtimeMode":"full-access"}),
    );
    let (kernel, root, model) = start(
        open,
        [vec![wider, delegate()], vec![Mock::text("within")], done()],
    )
    .await;
    let rows = run(&kernel, root).await;
    let page = kernel.watch(child(&rows).0, None).next().await.unwrap();
    assert_eq!(page.head.unwrap().spec.mode_ceiling, ceiling);
    assert_eq!(model.request_count(), 3);
    let closing = &model.requests()[2];
    assert!(result(closing, "wide", true).contains("exceeds the parent mode"));
    assert_eq!(result(closing, "dispatch", false), "within");
    kernel.shutdown().await.unwrap();
}

async fn grant(kernel: &Kernel, root: SessionId) -> (SessionId, GateId, [u8; 32]) {
    let (gate, row) = approval(&mut kernel.inbox(None)).await;
    assert_eq!(row.root, root);
    let Ask::Approval {
        subject: Some(subject),
        ..
    } = row.gate.ask
    else {
        panic!()
    };
    kernel
        .answer(gate, row.gate.revision, Answer::AcceptForSession)
        .await
        .unwrap();
    (row.session, gate, subject)
}

fn append() -> Mock {
    Mock::tool_call("append", "shell", json!({"command":"printf x >> log"}))
}

#[tokio::test]
async fn a_child_keeps_its_acceptance_for_the_session_under_its_root_session() {
    let dir = tempfile::tempdir().unwrap();
    let (kernel, root, _) = start(
        required(dir.path()),
        [
            vec![delegate(), append()],
            vec![append()],
            vec![Mock::text("appended")],
            done(),
        ],
    )
    .await;
    kernel
        .submit(root, input("go", WhenBusy::Reject))
        .await
        .unwrap();
    let (id, _, _) = grant(&kernel, root).await;
    let rows = through_turn(&mut kernel.watch(root, None), 1).await;
    assert_eq!(id, child(&rows).0);
    assert!(!rows.iter().any(|r| matches!(r.entry, Entry::Gate { .. })));
    assert_eq!(
        fs::read_to_string(dir.path().join("workspace/log")).unwrap(),
        "xx"
    );
    kernel.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_childs_acceptance_for_the_session_is_kept_under_its_root_session() {
    let dir = tempfile::tempdir().unwrap();
    let (kernel, root, _) = start(
        required(dir.path()),
        [
            vec![delegate()],
            vec![write("child")],
            vec![Mock::text("written")],
            done(),
        ],
    )
    .await;
    kernel
        .submit(root, input("go", WhenBusy::Reject))
        .await
        .unwrap();
    let (id, gate, subject) = grant(&kernel, root).await;
    let rows = through_turn(&mut kernel.watch(root, None), 1).await;
    assert_eq!(id, child(&rows).0);
    let kernel = kernel.reopen(dir.path().join("store")).await.unwrap();
    kernel
        .reader
        .read(move |db| {
            assert!(db.state(root)?.unwrap().grants.contains(&subject));
            assert!(db.state(id)?.unwrap().grants.is_empty());
            assert_eq!(
                db.gate(gate)?.unwrap().gate.answer,
                Some(Answer::AcceptForSession)
            );
            Ok(())
        })
        .await
        .unwrap();
    assert_eq!(
        fs::read_to_string(dir.path().join("workspace/child")).unwrap(),
        "written"
    );
    kernel.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_child_runs_what_its_root_session_accepted_without_asking() {
    let dir = tempfile::tempdir().unwrap();
    let (kernel, root, _) = start(
        required(dir.path()),
        [
            vec![append()],
            done(),
            vec![delegate()],
            vec![append()],
            vec![Mock::text("appended")],
            done(),
        ],
    )
    .await;
    let mut watch = kernel.watch(root, None);
    kernel
        .submit(root, input("once", WhenBusy::Reject))
        .await
        .unwrap();
    assert_eq!(grant(&kernel, root).await.0, root);
    through_turn(&mut watch, 1).await;
    kernel
        .submit(root, input("again", WhenBusy::Reject))
        .await
        .unwrap();
    let rows = through_turn(&mut watch, 2).await;
    let child = kernel.watch(child(&rows).0, None).next().await.unwrap();
    ended(&child.records, Outcome::Completed);
    assert!(!child
        .records
        .iter()
        .any(|r| matches!(r.entry, Entry::Gate { .. })));
    assert_eq!(
        fs::read_to_string(dir.path().join("workspace/log")).unwrap(),
        "xx"
    );
    kernel.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_writing_child_runs_beside_its_writing_parent() {
    let dir = tempfile::tempdir().unwrap();
    let (kernel, root, model) = start(
        chat(dir.path()),
        [
            vec![write("before"), delegate(), write("after")],
            vec![write("child")],
            vec![Mock::text("written")],
            done(),
        ],
    )
    .await;
    let rows = run(&kernel, root).await;
    let page = kernel.watch(child(&rows).0, None).next().await.unwrap();
    ended(&page.records, Outcome::Completed);
    assert_eq!(result(&model.requests()[3], "dispatch", false), "written");
    for name in ["before", "child", "after"] {
        assert_eq!(
            fs::read_to_string(dir.path().join("workspace").join(name)).unwrap(),
            "written"
        );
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

#[tokio::test]
async fn a_child_attempt_works_beside_its_callers_leases_only() {
    let dir = tempfile::tempdir().unwrap();
    let family = Arc::new(children::Family::default());
    let model = MockModel::from_stream_turns([
        vec![children::echo("parent"), delegate()],
        vec![children::echo("block")],
        vec![children::echo("other")],
        done(),
        vec![Mock::text("child")],
        done(),
    ]);
    let kernel = Kernel::start(
        mmdb::Store::create(dir.path().join("store")).unwrap(),
        Drivers {
            tools: family.clone(),
            ..drivers(dir.path(), model)
        },
    )
    .unwrap();
    let root = kernel.open(chat(dir.path())).await.unwrap();
    let other = kernel.open(chat(dir.path())).await.unwrap();
    kernel
        .submit(root, input("hold", WhenBusy::Reject))
        .await
        .unwrap();
    timeout(Duration::from_secs(10), family.0.entered.notified())
        .await
        .unwrap();
    let rows = kernel.watch(root, None).next().await.unwrap().records;
    let holder = child(&rows).0;
    let claims = kernel
        .reader
        .read(|db| Ok(db.claims().collect::<Result<Vec<_>, _>>()?))
        .await
        .unwrap();
    assert_eq!(claims.len(), 1);
    assert_eq!(claims[0].session, holder);
    let refused = run(&kernel, other).await;
    assert!(refused.iter().any(|r| matches!(
        r.entry,
        Entry::Outcome {
            attempt: 0,
            result: ToolResult::Err(_),
            ..
        }
    )));
    family.0.release.notify_one();
    ended(
        &through_turn(&mut kernel.watch(root, None), 1).await,
        Outcome::Completed,
    );
    assert_eq!(*family.0.calls.lock().unwrap(), ["parent", "block"]);
    kernel.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_child_spends_from_its_parents_limits_and_is_charged_back() {
    let dir = tempfile::tempdir().unwrap();
    let tokens = Mock::final_response_with_total_tokens;
    let read = || Mock::tool_call("look", "read", json!({"path":"note"}));
    let (kernel, root, model) = start(
        chat(dir.path()),
        [
            vec![delegate(), tokens(1000)],
            vec![Mock::text("first"), tokens(2000)],
            vec![delegate(), tokens(1000)],
            vec![read(), tokens(100)],
            vec![read(), tokens(100)],
            vec![Mock::text("parent done"), tokens(100)],
        ],
    )
    .await;
    fs::write(dir.path().join("workspace/note"), "ok").unwrap();
    let mut sub = input("go", WhenBusy::Reject);
    sub.budget.calls = Some(6);
    sub.budget.tokens = Some(1_000_000);
    kernel.submit(root, sub).await.unwrap();
    let rows = through_turn(&mut kernel.watch(root, None), 1).await;
    let ids: Vec<_> = rows
        .iter()
        .filter_map(|r| match r.entry {
            Entry::Child { session, .. } => Some(session),
            _ => None,
        })
        .collect();
    assert_eq!(ids.len(), 2);
    kernel
        .reader
        .read(move |db| {
            let left = |id| {
                let turn = db.turn(id, 1).unwrap().unwrap();
                (turn.budget.calls.unwrap(), turn.budget.tokens.unwrap())
            };
            assert_eq!(left(ids[0]), (3, 997_000));
            assert_eq!(left(ids[1]), (0, 995_800));
            assert_eq!(left(root), (0, 995_700));
            Ok(())
        })
        .await
        .unwrap();
    assert!(
        matches!(rows.last().unwrap().entry, Entry::TurnEnd{outcome:Outcome::Completed,usage} if usage.total_tokens==Some(4300))
    );
    let requests = model.requests();
    assert_eq!(requests.len(), 6);
    assert_eq!(requests[0].system, requests[5].system);
    assert_eq!(result(&requests[2], "dispatch", false), "first");
    assert!(result(&requests[5], "dispatch", true).contains("budget"));
    assert_eq!(
        rows.iter()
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
    kernel.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_childs_spend_is_charged_to_its_parents_action_once() {
    let dir = tempfile::tempdir().unwrap();
    let tokens = Mock::final_response_with_total_tokens;
    let (kernel, root, model) = start(
        chat(dir.path()),
        [
            vec![delegate(), tokens(3)],
            vec![Mock::text("answer"), tokens(40)],
            vec![Mock::text("done"), tokens(7)],
        ],
    )
    .await;
    let mut sub = input("go", WhenBusy::Reject);
    sub.budget.calls = Some(5);
    sub.budget.tokens = Some(100);
    let receipt = kernel.submit(root, sub.clone()).await.unwrap();
    let first = through_turn(&mut kernel.watch(root, None), 1).await;
    let kernel = kernel.reopen(dir.path().join("store")).await.unwrap();
    assert_eq!(kernel.submit(root, sub.clone()).await.unwrap(), receipt);
    sub.budget.tokens = Some(99);
    assert!(matches!(
        kernel.submit(root, sub).await,
        Err(Error::Rejected(Rejection::Conflict))
    ));
    let rows = kernel.watch(root, None).next().await.unwrap().records;
    assert_eq!(rows, first);
    assert_eq!(model.request_count(), 3);
    assert!(
        matches!(rows.last().unwrap().entry,Entry::TurnEnd{usage,..} if usage.total_tokens==Some(50))
    );
    let left = kernel
        .reader
        .read(move |db| Ok(db.turn(root, 1)?.unwrap().budget))
        .await
        .unwrap();
    assert_eq!((left.calls, left.tokens), (Some(2), Some(50)));
    kernel.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_parent_left_only_its_closing_call_delegates_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let (kernel, root, model) = start(chat(dir.path()), [vec![delegate()], done()]).await;
    let mut request = input("go", WhenBusy::Reject);
    request.budget.calls = Some(2);
    kernel.submit(root, request).await.unwrap();
    let rows = through_turn(&mut kernel.watch(root, None), 1).await;
    ended(&rows, Outcome::Completed);
    assert!(!rows
        .iter()
        .any(|r| matches!(r.entry, Entry::Child { .. } | Entry::Intent(_))));
    let requests = model.requests();
    assert_eq!(requests.len(), 2);
    assert!(result(&requests[1], "dispatch", true).contains("budget"));
    kernel.shutdown().await.unwrap();
}

#[test]
fn an_action_records_the_child_it_calls_before_it_runs() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store");
    let model = MockModel::from_stream_turns([vec![delegate()], vec![Mock::text("never")]]);
    let drivers = Drivers {
        tools: Arc::new(children::Family::default()),
        ..drivers(dir.path(), model.clone())
    };
    let cut = crash::interrupt(&path, drivers.clone(), chat(dir.path()), |e| {
        matches!(e, Entry::Child { .. })
    });
    let Entry::Child {
        session,
        call,
        brief,
    } = cut.record.entry
    else {
        panic!()
    };
    assert_eq!(brief, BlobRef::of(b"read note"));
    let kernel = crash::reopen(&path, drivers, &cut);
    crash::runtime().block_on(async {
        let rows = kernel.watch(cut.id, None).next().await.unwrap().records;
        assert!(rows.iter().any(
            |r| matches!(&r.entry,Entry::Intent(i) if i.call==call && r.seq+1==cut.record.seq)
        ));
        let page = kernel.watch(session, None).next().await.unwrap();
        assert_eq!(
            page.head.unwrap().spec.kind,
            SessionKind::Child {
                parent: cut.id,
                call
            }
        );
        assert!(matches!(
            page.records[0].entry,
            Entry::Input {
                author: Author::ChildBrief,
                ..
            }
        ));
        assert_eq!(model.request_count(), 1);
        kernel.shutdown().await.unwrap();
    });
}

use crate::agents::acp::peer::{Prompted, Script, ScriptedConnector};
use tokio::time::{advance, pause, resume, timeout, Duration};

pub(super) fn expert_call() -> Mock {
    Mock::tool_call(
        "peer",
        "delegate",
        json!({"task":"inspect","harness":"peer"}),
    )
}

struct Waiting {
    kernel: Kernel,
    root: SessionId,
    child: SessionId,
    agent: ScriptedConnector,
    model: MockModel,
}

impl Waiting {
    async fn start(cwd: &Path) -> Self {
        let (mut drivers, agent) = external::peer(
            cwd,
            Script::answering([Prompted::UntilCancelled { chunk: "holding" }]),
        );
        let model = MockModel::from_stream_turns([vec![expert_call()], done()]);
        drivers.tools = Arc::new(children::Family::default());
        drivers.model = Arc::new(model.clone());
        let mut sub = input("inspect", WhenBusy::Reject);
        sub.budget.deadline_ms = Some(drivers.clock.now_ms() + 60_000);
        let kernel =
            Kernel::start(mmdb::Store::create(cwd.join("store")).unwrap(), drivers).unwrap();
        let root = kernel.open(required(cwd)).await.unwrap();
        kernel.submit(root, sub).await.unwrap();
        let mut watch = kernel.watch(root, None);
        let child = timeout(Duration::from_secs(10), async {
            loop {
                for r in watch.next().await.unwrap().records {
                    if let Entry::Child { session, .. } = r.entry {
                        return session;
                    }
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(
            cancel::preview(&mut kernel.watch(child, None)).await.text,
            "holding"
        );
        Self {
            kernel,
            root,
            child,
            agent,
            model,
        }
    }

    async fn settled(self, parent: Outcome) {
        let rows = through_turn(&mut self.kernel.watch(self.root, None), 1).await;
        ended(&rows, parent.clone());
        assert!(rows.iter().any(|r| matches!(
            r.entry,
            Entry::ChildEnd {
                outcome: Outcome::Cancelled,
                ..
            }
        )));
        let page = self.kernel.watch(self.child, None).next().await.unwrap();
        ended(&page.records, Outcome::Cancelled);
        assert!(!page
            .records
            .iter()
            .any(|r| matches!(r.entry, Entry::Model { .. })));
        assert_eq!(self.agent.seen.lock().unwrap().cancels, 1);
        assert_eq!(
            self.model.request_count(),
            if parent == Outcome::Cancelled { 1 } else { 2 }
        );
        self.kernel.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn a_child_call_stops_with_its_parent() {
    let dir = tempfile::tempdir().unwrap();
    let live = Waiting::start(dir.path()).await;
    live.kernel.stop(live.root).await.unwrap();
    live.settled(Outcome::Cancelled).await;
}

#[tokio::test]
async fn a_child_call_at_its_deadline_closes_its_turn() {
    let dir = tempfile::tempdir().unwrap();
    let live = Waiting::start(dir.path()).await;
    pause();
    advance(Duration::from_secs(61)).await;
    resume();
    live.settled(Outcome::Cancelled).await;
}

#[tokio::test]
async fn a_child_call_its_caller_stops_waiting_for_is_cancelled() {
    let dir = tempfile::tempdir().unwrap();
    let live = Waiting::start(dir.path()).await;
    // The caller is the tree. Losing the preview subscriber is not a stop.
    assert_eq!(live.agent.seen.lock().unwrap().cancels, 0);
    live.kernel.stop(live.child).await.unwrap();
    live.settled(Outcome::Completed).await;
}

#[tokio::test]
async fn delegation_attenuates_to_the_current_mode_even_with_a_wider_head() {
    let dir = tempfile::tempdir().unwrap();
    let (kernel, root, _) = start(chat(dir.path()), [vec![delegate()], done(), done()]).await;
    let plan = EffectiveMode {
        requested: Some(miumiu_core::permission::RuntimeMode::FullAccess),
        interaction: InteractionMode::Plan,
        ..Default::default()
    };
    kernel.change_mode(root, ask_mode(plan)).await.unwrap();
    let rows = run(&kernel, root).await;
    let (id, _) = child(&rows);
    assert_eq!(kernel.head(id).await.unwrap().head.spec.mode_ceiling, plan);
    assert!(matches!(
        kernel.change_mode(id, ask_mode(plan)).await,
        Err(Error::Rejected(Rejection::Denied))
    ));
    kernel.shutdown().await.unwrap();
}

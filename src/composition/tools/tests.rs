use super::*;
use crate::{
    kernel::{
        ports::{Invocation, SystemClock, ToolHost, ToolOffer},
        Drivers, Kernel, OpenSession,
    },
    llm::providers::mock::{MockModel, MockStreamEvent as Mock},
    mcp::{
        bridge::McpToolBridge,
        client::{testing::echo_server, McpClientManager},
    },
    tools::{
        confinement::ProcessPolicy,
        sandbox::{ProtectedPath, Protection, SandboxLimits},
    },
};
use miumiu_core::{
    decide::{args_digest, Completion, Submission, WhenBusy},
    entry::{Author, Entry, Intent, Outcome, Part, ToolPolicy},
    permission::InteractionMode,
    profiles::{standard_snapshot, EXTENSION_MCP, EXTENSION_SKILLS, WORKSPACE_READ},
    session::{AgentRef, CallId, Model, ReceiptId, SessionId, SessionKind, SessionSpec},
    FeatureScopeId,
};
use serde_json::{json, Value};
use std::{fs, path::Path, time::Duration};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

fn session(cwd: &Path) -> SessionSpec {
    let id = SessionId(Uuid::now_v7());
    SessionSpec {
        id,
        session_root: id,
        disclose_memory: false,
        memory_visible_from: 1,
        kind: SessionKind::Chat,
        agent: AgentRef::Builtin {
            route: "builtin".into(),
        },
        cwd: cwd.canonicalize().unwrap(),
        agents_files: Vec::new(),
        project: None,
        mode_ceiling: Default::default(),
        features: standard_snapshot(),
        model: Model {
            id: "mock-model".into(),
            reasoning_effort: None,
        },
        forked_from: None,
        epoch: 1,
        visible_from: 1,
    }
}

fn offer(host: &dyn ToolHost, session: &SessionSpec, name: &str) -> ToolOffer {
    host.snapshot(session)
        .unwrap()
        .into_iter()
        .find(|t| t.definition.name == name)
        .unwrap()
}

async fn call(
    host: &dyn ToolHost,
    spec: &SessionSpec,
    tool: &ToolOffer,
    args: Value,
) -> Completion {
    let intent = Intent {
        call: CallId(Uuid::now_v7()),
        attempt: 1,
        effect: tool.effect.effect_class,
        key: None,
        claim: None,
        policy: ToolPolicy {
            execution: tool.execution,
            tool: tool.definition.name.clone(),
            args_digest: args_digest(&args),
            target: spec.cwd.display().to_string(),
            revision: tool.revision.clone(),
            boundary: [0; 32],
            permitted: true,
            receiver_guarantee: None,
        },
    };
    host.invoke(
        Invocation {
            session: spec,
            intent: &intent,
            arguments: &args,
        },
        CancellationToken::new(),
    )
    .await
}

fn value(result: Completion) -> Value {
    let Completion::Ok(text) = result else {
        panic!("unexpected result {result:?}")
    };
    serde_json::from_str(&text).unwrap()
}

#[tokio::test]
async fn workspaces_keep_separate_handlers_limits_and_live_grants() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = |name: &str| {
        let root = dir.path().join(name);
        fs::create_dir(&root).unwrap();
        fs::write(root.join("note"), format!("{name} private")).unwrap();
        session(&root)
    };
    let a = workspace("one");
    let b = workspace("two");
    let private = workspace("private");
    let policy = Sandbox::protecting(
        a.cwd.clone(),
        SandboxLimits {
            max_read_bytes: 3,
            ..Default::default()
        },
        &[ProtectedPath::new(&private.cwd, Protection::DaemonOwned)],
        &[],
        ProcessPolicy::default(),
    )
    .unwrap();
    let registry = Arc::new(ToolRegistry::new());
    let (host, _) = session_tools(registry.clone(), policy, &[]).unwrap();
    let read_a = offer(&host, &a, "read");
    let read_b = offer(&host, &b, "read");
    let args = json!({"path":"note"});
    let (one, two) = tokio::join!(
        call(&host, &a, &read_a, args.clone()),
        call(&host, &b, &read_b, args.clone())
    );
    for (result, expected) in [(one, "one"), (two, "two")] {
        let read = value(result);
        assert_eq!(read["truncated"], true);
        let content = read["content"].as_str().unwrap();
        assert_eq!(content.lines().next(), Some(expected));
        assert!(!content.contains("private"));
    }
    assert!(matches!(
        call(&host, &b, &read_a, args.clone()).await,
        Completion::Err(_)
    ));
    assert!(host.snapshot(&private).is_err());
    let mut limited = b.clone();
    limited.features = b.features.attenuate("limited", &[WORKSPACE_READ]).unwrap();
    let names: Vec<_> = host
        .snapshot(&limited)
        .unwrap()
        .into_iter()
        .map(|t| t.definition.name)
        .collect();
    assert_eq!(names, ["glob", "grep", "read"]);
    let write = offer(&host, &b, "write");
    let mut plan = b.clone();
    plan.mode_ceiling.interaction = InteractionMode::Plan;
    let change = json!({"path":"note","content":"overwrite"});
    assert!(matches!(
        call(&host, &plan, &write, change.clone()).await,
        Completion::Err(_)
    ));
    assert!(matches!(
        call(&host, &limited, &write, change.clone()).await,
        Completion::Err(_)
    ));
    assert_eq!(
        fs::read_to_string(b.cwd.join("note")).unwrap(),
        "two private"
    );

    fs::rename(&b.cwd, dir.path().join("previous")).unwrap();
    fs::create_dir(&b.cwd).unwrap();
    assert!(matches!(
        call(&host, &b, &write, change.clone()).await,
        Completion::Err(_)
    ));
    assert!(!b.cwd.join("note").exists());
    value(call(&host, &b, &offer(&host, &b, "write"), change).await);
    assert_eq!(fs::read_to_string(b.cwd.join("note")).unwrap(), "overwrite");
    drop(host);
    assert!(registry
        .snapshot(FeatureScopeId::GLOBAL, &a.features)
        .list_tools()
        .is_empty());
}

fn start(dir: &Path, host: Arc<SessionToolHost>, model: &MockModel) -> Kernel {
    use miumiu_core::permission::{Bound, DriverModes, RuntimeMode, RuntimeModes};
    Kernel::start(
        mmdb::Store::create(dir.join("store")).unwrap(),
        Drivers {
            alignment: Arc::new(crate::memory::FactCard),
            modes: Arc::new(crate::kernel::ModePolicy {
                bound: Bound::ceiling(RuntimeMode::FullAccess),
                builtin: DriverModes::Runtime(RuntimeModes::of(&RuntimeMode::ALL)),
                external: Default::default(),
            }),
            model: Arc::new(model.clone()),
            tools: host,
            clock: Arc::new(SystemClock),
            external: Default::default(),
            turn_limits: Default::default(),
            input_tokens: Arc::new(|_| Ok(128_000)),
        },
    )
    .unwrap()
}

async fn run(kernel: &Kernel, session: SessionSpec) {
    let id = kernel.open(open(session)).await.unwrap();
    turn(kernel, id).await;
}

fn open(spec: SessionSpec) -> OpenSession {
    OpenSession {
        agent: spec.agent,
        project: None,
        cwd: spec.cwd,
        agents_files: spec.agents_files,
        mode: spec.mode_ceiling,
        features: spec.features,
        model: spec.model,
        system: "Test".into(),
        disclose_memory: false,
    }
}

async fn turn(kernel: &Kernel, id: SessionId) {
    kernel
        .submit(
            id,
            Submission {
                receipt: ReceiptId(Uuid::now_v7()),
                author: Author::Owner,
                parts: vec![Part::Text("test".into())],
                reply_to: None,
                self_contained: false,
                when_busy: WhenBusy::Reject,
                budget: Default::default(),
            },
        )
        .await
        .unwrap();
    let mut watch = kernel.watch(id, None);
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            for record in watch.next().await.unwrap().records {
                if let Entry::TurnEnd { outcome, .. } = record.entry {
                    assert_eq!(outcome, Outcome::Completed);
                    return;
                }
            }
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn a_frozen_table_cannot_gain_or_dispatch_a_revoked_mcp_tool() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().join("workspace");
    fs::create_dir(&cwd).unwrap();
    let registry = Arc::new(ToolRegistry::new());
    let policy = Sandbox::new(cwd.clone(), Default::default()).unwrap();
    let (host, _) = session_tools(registry.clone(), policy, &[]).unwrap();
    let host = Arc::new(host);
    let mut spec = session(&cwd);
    spec.features = spec
        .features
        .attenuate("mcp-only", &[EXTENSION_MCP])
        .unwrap();
    let name = "mcp__remote__echo";
    let args = json!({"text":"hello"});
    let model = MockModel::from_stream_turns((0..3).flat_map(|i| {
        [
            vec![Mock::tool_call(format!("call-{i}"), name, args.clone())],
            vec![Mock::text("done")],
        ]
    }));
    let kernel = start(dir.path(), host.clone(), &model);
    let before = kernel.open(open(spec.clone())).await.unwrap();
    let server = echo_server().await;
    let manager = Arc::new(McpClientManager::new());
    let bridge = McpToolBridge::new(manager.clone(), FeatureScopeId::GLOBAL);
    let config = serde_json::from_value(json!({"url":server.url})).unwrap();
    manager.connect("remote", &config).await.unwrap();
    bridge.reconcile(&registry).await.unwrap();
    let cached = offer(host.as_ref(), &spec, name);
    turn(&kernel, before).await;
    run(&kernel, spec.clone()).await;
    let live = kernel.open(open(spec.clone())).await.unwrap();
    manager.disconnect("remote").await.unwrap();
    bridge.reconcile(&registry).await.unwrap();
    assert!(host.snapshot(&spec).unwrap().is_empty());
    assert!(matches!(
        call(host.as_ref(), &spec, &cached, args).await,
        Completion::Err(_)
    ));
    turn(&kernel, live).await;
    let requests = model.requests();
    assert!(requests[0].tools.is_empty());
    assert!(requests[1]
        .messages
        .last()
        .unwrap()
        .text_estimate()
        .contains("not authorized"));
    assert_eq!(requests[2].tools[0].name, name);
    assert!(requests[3]
        .messages
        .last()
        .unwrap()
        .text_estimate()
        .contains("hello"));
    assert_eq!(requests[4].tools, requests[2].tools);
    assert!(requests[5]
        .messages
        .last()
        .unwrap()
        .text_estimate()
        .contains("not authorized"));
    kernel.shutdown().await.unwrap();
}

#[tokio::test]
async fn skill_instructions_and_delegation_follow_the_session_grant() {
    let dir = tempfile::tempdir().unwrap();
    let docs = dir.path().join("guide");
    let cwd = dir.path().join("workspace");
    fs::create_dir(&docs).unwrap();
    fs::create_dir(&cwd).unwrap();
    fs::write(
        docs.join("SKILL.md"),
        "---\nname: Guide\n---\noriginal instructions",
    )
    .unwrap();
    let registry = Arc::new(ToolRegistry::new());
    let policy = Sandbox::new(cwd.clone(), Default::default()).unwrap();
    let (host, skills) = session_tools(registry, policy, &[docs.display().to_string()]).unwrap();
    assert_eq!(skills.packages[0].name, "Guide");
    fs::write(docs.join("SKILL.md"), "changed").unwrap();
    let spec = session(&cwd);
    let mut limited = spec.clone();
    limited.features = spec
        .features
        .attenuate("reader", &[EXTENSION_SKILLS])
        .unwrap();
    assert_eq!(host.snapshot(&limited).unwrap().len(), 1);
    let reader = offer(&host, &limited, "skill_read");
    let instructions = value(call(&host, &limited, &reader, json!({"name":"Guide"})).await);
    assert_eq!(instructions["body"], "original instructions");
    let delegate = offer(&host, &spec, "delegate");
    let task = json!({"task":"check this"});
    assert!(matches!(
        call(&host, &spec, &delegate, task.clone()).await,
        Completion::Err(_)
    ));
    let model = MockModel::from_stream_turns([
        vec![Mock::tool_call("one", "delegate", task)],
        vec![Mock::text("child response")],
        vec![Mock::text("root response")],
    ]);
    let kernel = start(dir.path(), Arc::new(host), &model);
    run(&kernel, spec).await;
    let requests = model.requests();
    assert!(requests[0].tools.iter().any(|t| t.name == "delegate"));
    assert!(!requests[1].tools.iter().any(|t| t.name == "delegate"));
    assert!(requests[2]
        .messages
        .last()
        .unwrap()
        .text_estimate()
        .contains("child response"));
    kernel.shutdown().await.unwrap();
}

#[tokio::test]
async fn runtime_profile_cannot_grant_an_unconfined_shell() {
    let temp = tempfile::tempdir().unwrap();
    let spec = session(temp.path());
    let missing = ProcessPolicy::probe("/nonexistent/sandbox-exec".into(), Vec::new()).await;
    for (processes, confined) in [(missing, false), (ProcessPolicy::default(), true)] {
        let policy =
            Sandbox::protecting(spec.cwd.clone(), Default::default(), &[], &[], processes).unwrap();
        let registry = Arc::new(ToolRegistry::new());
        let (host, _) = session_tools(registry.clone(), policy, &[]).unwrap();
        let offers = host.snapshot(&spec).unwrap();
        assert_eq!(
            offers.iter().any(|t| t.definition.name == "shell"),
            confined
        );
        for name in ["read", "write", "delegate"] {
            assert!(offers.iter().any(|t| t.definition.name == name), "{name}");
        }
        for tool in offers {
            use miumiu_core::tool::ApprovalClass;
            let name = tool.definition.name;
            let expected = match name.as_str() {
                "write" | "edit" => ApprovalClass::WorkspaceEdit,
                "delegate" => ApprovalClass::Child,
                _ => ApprovalClass::Command,
            };
            assert_eq!(tool.effect.approval, expected, "{name}");
            assert_eq!(
                registry.distillable(&name),
                matches!(name.as_str(), "web_fetch" | "web_search")
            );
        }
    }
}

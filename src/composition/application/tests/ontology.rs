use super::{wire::turn, *};
use crate::{
    agents::acp::peer::{Prompted, Script, ScriptedConnector},
    llm::providers::mock::MockStreamEvent as Mock,
    ontology::tests::{self as ontology, SEARCH, SECRET},
};
use miumiu_core::{
    entry::{Entry, ToolResult},
    FeatureScopeId,
};
use tokio::{io::AsyncReadExt, net::TcpListener};

async fn composed(
    paths: &RuntimePaths,
    model: &MockModel,
    peer: Option<ScriptedConnector>,
) -> (Composition, Arc<ToolRegistry>) {
    let model = model.clone();
    let connect: ConnectModel = Arc::new(move |_| Ok(Arc::new(model.clone())));
    let mut registry = None;
    let app = Composition::start_with_alignment(
        paths,
        fixed(connect),
        Arc::new(crate::memory::FactCard),
        |drivers, tools| {
            registry = Some(tools.clone());
            if let Some(peer) = peer {
                let entry =
                    serde_json::from_value(json!({"command":"scripted","modes":{"plan":"plan"}}))
                        .unwrap();
                let sandbox = Sandbox::new(
                    Path::new(&paths.default_workspace).to_owned(),
                    Default::default(),
                )
                .unwrap();
                let agent = acp::AcpDriver::new("review".into(), entry, Box::new(peer), sandbox);
                assert!(drivers
                    .external
                    .insert("review".into(), Arc::new(agent))
                    .is_some());
            }
        },
    )
    .await
    .unwrap();
    (app, registry.unwrap())
}

#[tokio::test]
async fn incognito_external_root_is_excluded_from_memory_upkeep() {
    let dir = tempfile::tempdir().unwrap();
    let paths = fixture(&dir, config());
    let peer = ScriptedConnector::new(Script::answering([Prompted::Answer {
        chunks: vec!["reviewed"],
        stop: acp_core::schema::StopReason::EndTurn,
    }]));
    let distiller = MockModel::default();
    let (app, _) = composed(&paths, &distiller, Some(peer)).await;
    let open = app
        .prepare_session(SessionOptions {
            agent: SessionAgent::External("review"),
            memory: SessionMemory::Off,
            ..Default::default()
        })
        .await
        .unwrap();
    let id = app.kernel().open(open).await.unwrap();
    turn(app.kernel(), id, 0, "review").await;
    memory::assert_no_memory_upkeep(&app, id, &distiller).await;
    app.shutdown().await.unwrap();
}

#[tokio::test]
async fn standard_without_configuration_offers_no_ontology() {
    let dir = tempfile::tempdir().unwrap();
    let paths = fixture(&dir, config());
    let model = MockModel::from_stream_turns([vec![Mock::text("ok")]]);
    let app = start(&paths, &model).await;
    assert!(app.features().contains_feature_id(KNOWLEDGE_ONTOLOGY));
    let id = app
        .kernel()
        .open(app.prepare_session(Default::default()).await.unwrap())
        .await
        .unwrap();
    turn(app.kernel(), id, 0, "hello").await;
    assert!(!model.requests()[0]
        .tools
        .iter()
        .any(|tool| tool.name.starts_with("ontology_")));
    app.shutdown().await.unwrap();
}

#[tokio::test]
async fn pending_handshake_never_blocks_start_bootstrap_chat_memory_or_acp() {
    let dir = tempfile::tempdir().unwrap();
    let hole = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", hole.local_addr().unwrap());
    let mut cfg = config();
    cfg["ontology"] = json!(ontology::config(dir.path(), url.clone()));
    let paths = fixture(&dir, cfg);
    let peer = ScriptedConnector::new(Script::answering([Prompted::Answer {
        chunks: vec!["reviewed"],
        stop: acp_core::schema::StopReason::EndTurn,
    }]));
    let model = MockModel::from_stream_turns([vec![Mock::text("ok")]]);
    // A connect awaited during startup would make the accept branch win.
    let (app, _) = tokio::select! {
        biased;
        app=composed(&paths,&model,Some(peer.clone()))=>app,
        _=hole.accept()=>panic!("ontology connected before startup returned"),
    };
    let (mut socket, _) = timeout(Duration::from_secs(10), hole.accept())
        .await
        .unwrap()
        .unwrap();
    let mut packet = [0; 8192];
    let n = socket.read(&mut packet).await.unwrap();
    assert!(packet[..n].starts_with(b"POST "));
    assert_eq!(
        *app.ontology.as_ref().unwrap().borrow(),
        OntologyStatus::Connecting
    );
    let bootstrap = crate::rpc::control::bootstrap(&app).await.unwrap();
    assert_eq!(bootstrap.data_root, paths.root);
    let kernel = app.kernel();
    let id = kernel
        .open(app.prepare_session(Default::default()).await.unwrap())
        .await
        .unwrap();
    turn(kernel, id, 0, "hello").await;
    assert!(!model.requests()[0].tools.iter().any(|t| t.name == SEARCH));
    let fact = kernel
        .remember(
            Uuid::now_v7(),
            FactClass::Personal,
            Scope::Global,
            "first".into(),
        )
        .await
        .unwrap();
    let external = app
        .prepare_session(SessionOptions {
            agent: SessionAgent::External("review"),
            ..Default::default()
        })
        .await
        .unwrap();
    let expert = kernel.open(external).await.unwrap();
    turn(kernel, expert, 0, "review").await;
    {
        let seen = peer.seen.lock().unwrap();
        assert_eq!(seen.mcp_counts, [0]);
        assert_eq!(seen.prompts.len(), 1);
        assert!(!format!("{seen:?}").contains(SECRET));
        assert!(!format!("{seen:?}").contains(&url));
    }
    let revised = kernel
        .revise(
            Uuid::now_v7(),
            fact.id,
            Some(fact.revision),
            "edited".into(),
        )
        .await
        .unwrap();
    assert_eq!(revised.text, "edited");
    // The same request is still outstanding. No reply, timeout or reconnect.
    loop {
        match socket.try_read(&mut packet) {
            Ok(0) => panic!("handshake ended before independent work completed"),
            Ok(_) => continue,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
            Err(e) => panic!("{e}"),
        }
    }
    assert!(futures::poll!(Box::pin(hole.accept())).is_pending());
    app.shutdown().await.unwrap();
}

#[tokio::test]
async fn frozen_offers_live_plan_checks_and_distillation_keep_evidence_scoped() {
    let dir = tempfile::tempdir().unwrap();
    let fake = ontology::fake(true, false).await;
    let hold = fake.discovery.acquire().await.unwrap();
    let mut cfg = config();
    cfg["ontology"] = json!(ontology::config(dir.path(), fake.url.clone()));
    let paths = fixture(&dir, cfg);
    let search = |id| {
        Mock::tool_call(
            id,
            SEARCH,
            json!({"search_query":"tea","published_only":false}),
        )
    };
    let model = MockModel::from_stream_turns([
        vec![search("read")],
        vec![Mock::text("found")],
        vec![Mock::text(r#"{"changes":[]}"#)],
        vec![search("late")],
        vec![Mock::text("declined")],
        vec![search("planned")],
        vec![Mock::text("declined")],
        vec![Mock::text("early")],
    ]);
    let (app, tools) = composed(&paths, &model, None).await;
    let early = app
        .kernel()
        .open(app.prepare_session(Default::default()).await.unwrap())
        .await
        .unwrap();
    drop(hold);
    timeout(Duration::from_secs(10), async {
        while tools
            .snapshot(FeatureScopeId::GLOBAL, app.features())
            .get(SEARCH)
            .is_none()
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(!tools.distillable(SEARCH));
    assert!(app
        .sandbox
        .protects(&dir.path().join("token").canonicalize().unwrap()));
    let kernel = app.kernel();
    let id = kernel
        .open(app.prepare_session(Default::default()).await.unwrap())
        .await
        .unwrap();
    let through = turn(kernel, id, 0, "find tea").await;
    assert!(model.requests()[0].tools.iter().any(|t| t.name == SEARCH));
    assert!(format!("{:?}", model.requests()[1].messages).contains("PRIVATE-EVIDENCE"));
    let mut upkeep = MemoryUpkeep::new(app.router.clone(), tools, app.config.memory.clone());
    let now = kernel
        .sessions()
        .await
        .unwrap()
        .iter()
        .map(|session| session.last_activity_ms)
        .max()
        .unwrap()
        + 11 * 60_000;
    upkeep.run_once(kernel, now).await.unwrap();
    assert_eq!(kernel.distilled_through(id).await.unwrap(), through);
    let shown = model.requests()[2].messages[0].text_estimate();
    assert!(
        shown.contains("find tea")
            && shown.contains("found")
            && !shown.contains("PRIVATE-EVIDENCE")
    );
    let plan = Asked {
        interaction: Some(InteractionMode::Plan),
        ..Default::default()
    };
    kernel.change_mode(id, plan).await.unwrap();
    turn(kernel, id, through, "plan").await;
    let other = kernel
        .open(
            app.prepare_session(SessionOptions {
                mode: plan,
                ..Default::default()
            })
            .await
            .unwrap(),
        )
        .await
        .unwrap();
    turn(kernel, other, 0, "plan from open").await;
    for (session, after) in [(id, through), (other, 0)] {
        let rows = kernel
            .watch(session, Some(after))
            .next()
            .await
            .unwrap()
            .records;
        assert!(rows.iter().any(|r| matches!(
            r.entry,
            Entry::Outcome {
                result: ToolResult::Err(_),
                ..
            }
        )));
    }
    assert!(!model.requests()[5]
        .tools
        .iter()
        .any(|tool| tool.name.starts_with("ontology_")));
    turn(kernel, early, 0, "opened before discovery").await;
    assert!(!model.requests()[7].tools.iter().any(|t| t.name == SEARCH));
    assert_eq!(fake.calls.lock().unwrap().len(), 1);
    assert!(!format!("{:?}", model.requests()).contains(SECRET));
    app.shutdown().await.unwrap();
}

#[tokio::test]
async fn pending_write_approval_survives_ontology_reconnect() {
    use crate::tools::types::ToolInvocationContext;
    use miumiu_core::entry::Answer;

    let dir = tempfile::tempdir().unwrap();
    let fake = ontology::fake(false, false).await;
    let mut cfg = config();
    cfg["ontology"] = json!(ontology::config(dir.path(), fake.url.clone()));
    let paths = fixture(&dir, cfg);
    let model = MockModel::from_stream_turns([
        vec![Mock::tool_call(
            "write-note",
            "write",
            json!({"path":"note.txt","content":"approved"}),
        )],
        vec![Mock::text("done")],
    ]);
    let (app, tools) = composed(&paths, &model, None).await;
    let offers = || tools.snapshot(FeatureScopeId::GLOBAL, app.features());
    let kernel = app.kernel();
    let mut open = app.prepare_session(Default::default()).await.unwrap();
    open.mode.runtime = RuntimeMode::ApprovalRequired;
    let id = kernel.open(open).await.unwrap();
    let mut inbox = kernel.inbox(None);
    let approve = async {
        let (gate, row) = loop {
            if let Some(pending) = inbox
                .next()
                .await
                .unwrap()
                .gates
                .into_iter()
                .find(|(_, row)| row.gate.answer.is_none())
            {
                break pending;
            }
        };
        while offers().get(SEARCH).is_none() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let hold = fake.discovery.acquire().await.unwrap();
        let ctx = ToolInvocationContext::global(app.features());
        assert!(
            !offers()
                .execute(SEARCH, &json!({"search_query":"reflect"}), &ctx)
                .await
                .success
        );
        while offers().get(SEARCH).is_some() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        drop(hold);
        while offers().get(SEARCH).is_none() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(!app.workspace().join("note.txt").exists());
        kernel
            .answer(gate, row.gate.revision, Answer::Accept)
            .await
            .unwrap();
    };
    tokio::join!(
        turn(kernel, id, 0, "write a note"),
        timeout(Duration::from_secs(12), approve)
    )
    .1
    .unwrap();
    assert_eq!(
        fs::read_to_string(app.workspace().join("note.txt")).unwrap(),
        "approved"
    );
    app.shutdown().await.unwrap();
}

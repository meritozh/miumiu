//! Drive real tree dispatch, the scoped tool host and MMDB with scripted requests.
use super::{wire::turn, *};
use crate::{
    kernel::memory::{Distillation, DistilledChange},
    llm::providers::mock::MockStreamEvent as Mock,
};
use miumiu_core::{
    alignment::{Tier, MAX_RECALL_BYTES, MAX_ZOOM_BYTES},
    entry::{ContextKind, Entry, Execution, ToolResult},
    memory::SENSITIVE_ITEM_WITHHELD,
    model::ModelRequest,
    session::SessionId,
};

fn offered(request: &ModelRequest, name: &str) -> bool {
    request.tools.iter().any(|tool| tool.name == name)
}

async fn results(kernel: &Kernel, id: SessionId, turn: u64) -> Vec<ToolResult> {
    kernel
        .watch(id, None)
        .next()
        .await
        .unwrap()
        .records
        .into_iter()
        .filter(|r| r.turn == turn)
        .filter_map(|r| match r.entry {
            Entry::Outcome { result, .. } => Some(result),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn remember_is_only_inferred_and_hidden_in_plan_at_open_and_live_dispatch() {
    let dir = tempfile::tempdir().unwrap();
    let paths = fixture(&dir, config());
    let remember =
        |id, text| Mock::tool_call(id, "remember", json!({"statement":text,"class":"personal"}));
    let model = MockModel::from_stream_turns([
        vec![
            remember("propose", "tea with lemon"),
            remember("sensitive", "password=abc"),
            Mock::tool_call(
                "forge",
                "remember",
                json!({"statement":"tea","class":"personal","tier":"owner_stated"}),
            ),
            Mock::tool_call(
                "search",
                "recall",
                json!({"query":"tea","class":"personal"}),
            ),
        ],
        vec![Mock::text("submitted")],
        vec![remember("late", "plan change")],
        vec![Mock::text("declined")],
        vec![remember("at-open", "also declined")],
        vec![Mock::text("planning")],
    ]);
    let app = start(&paths, &model).await;
    let kernel = app.kernel();
    let owner = kernel
        .remember(
            Uuid::now_v7(),
            FactClass::Personal,
            Scope::Global,
            "tea habit".into(),
        )
        .await
        .unwrap();
    let id = kernel
        .open(app.prepare_session(Default::default()).await.unwrap())
        .await
        .unwrap();
    let head = kernel.head(id).await.unwrap().head;
    let through = turn(kernel, id, 0, "Remember my tea order.").await;
    let records = kernel.watch(id, None).next().await.unwrap().records;
    let intents: Vec<_> = records
        .iter()
        .filter_map(|r| match &r.entry {
            Entry::Intent(i) => Some(i),
            _ => None,
        })
        .collect();
    assert_eq!(intents.len(), 3);
    assert!(intents
        .iter()
        .all(|i| i.policy.execution == Execution::Memory));
    assert_eq!(
        intents[0].effect,
        miumiu_core::EffectClass::NonIdempotentWrite
    );
    assert_eq!(intents[2].effect, miumiu_core::EffectClass::ReadOnly);
    let output = results(kernel, id, 1).await;
    assert!(
        matches!(
            output.as_slice(),
            [
                ToolResult::Ok(_),
                ToolResult::Err(_),
                ToolResult::Err(_),
                ToolResult::Ok(_)
            ]
        ),
        "{output:?}"
    );
    let found = output[3].text();
    assert!(found.len() <= MAX_RECALL_BYTES);
    assert!(found.starts_with("[owner_stated] personal "));
    assert!(found.contains("[inferred] personal ") && found.contains("tea with lemon"));
    assert!(found.contains("source_expired=false"));
    let facts = kernel.memories(None, None, 10).await.unwrap().memories;
    assert_eq!(facts.len(), 2);
    assert_eq!(facts[0].tier, Tier::Inferred);
    assert_eq!(
        facts[0].sources,
        [crate::kernel::memory::Source {
            session: id,
            seq: 1
        }]
    );
    let plan = Asked {
        interaction: Some(InteractionMode::Plan),
        ..Default::default()
    };
    kernel.change_mode(id, plan).await.unwrap();
    turn(kernel, id, through, "plan now").await;
    assert!(matches!(
        results(kernel, id, 2).await.as_slice(),
        [ToolResult::Err(_)]
    ));
    let planned = app
        .prepare_session(SessionOptions {
            mode: plan,
            ..Default::default()
        })
        .await
        .unwrap();
    let other = kernel.open(planned).await.unwrap();
    turn(kernel, other, 0, "only plan").await;
    assert!(matches!(
        results(kernel, other, 1).await.as_slice(),
        [ToolResult::Err(_)]
    ));
    assert_eq!(
        kernel.memories(None, None, 10).await.unwrap().memories,
        facts
    );
    assert_eq!(
        kernel.head(other).await.unwrap().head.card_facts,
        [owner.id].into()
    );
    assert_eq!(
        kernel.head(id).await.unwrap().head.owner_card,
        head.owner_card
    );
    let requests = model.requests();
    assert!(offered(&requests[0], "remember"));
    assert!(!offered(&requests[4], "remember"));
    assert!(offered(&requests[4], "recall") && offered(&requests[4], "zoom"));
    for request in requests {
        assert!(!request.system.unwrap().contains("tea with lemon"));
    }
    app.shutdown().await.unwrap();
}

pub(super) async fn assert_no_memory_upkeep(
    app: &Composition,
    id: SessionId,
    distiller: &MockModel,
) {
    let kernel = app.kernel();
    let summary = kernel.head(id).await.unwrap();
    assert!(!summary
        .head
        .spec
        .features
        .contains_feature_id(KNOWLEDGE_MEMORY));
    assert!(!summary.head.spec.disclose_memory && summary.head.owner_card.is_none());
    assert!(summary.head.card_facts.is_empty());
    let config = app.config.memory.clone();
    let past_decay = (u64::from(config.decay_after_days) + 1) * 86_400_000;
    let mut upkeep = MemoryUpkeep::new(app.router.clone(), Arc::new(ToolRegistry::new()), config);
    for idle in [11 * 60_000, past_decay] {
        upkeep
            .run_once(kernel, summary.last_activity_ms + idle)
            .await
            .unwrap();
        assert_eq!(distiller.request_count(), 0);
        assert_eq!(kernel.distilled_through(id).await.unwrap(), 0);
        assert!(kernel.head(id).await.unwrap().expired_at_ms.is_none());
    }
}

fn recall_attempt() -> MockModel {
    MockModel::from_stream_turns([
        vec![Mock::tool_call("try", "recall", json!({"query":"private"}))],
        vec![Mock::text("ok")],
    ])
}

async fn start_with_routes(
    paths: &RuntimePaths,
    primary: &MockModel,
    other: &MockModel,
) -> Composition {
    let (primary, other) = (primary.clone(), other.clone());
    Composition::start_with(
        paths,
        fixed(Arc::new(move |route| {
            Ok(Arc::new(if route.model.id == "fixture" {
                primary.clone()
            } else {
                other.clone()
            }))
        })),
    )
    .await
    .unwrap()
}

async fn chat_without_disclosure(
    app: &Composition,
    chat: &MockModel,
    options: SessionOptions<'_>,
) -> (SessionId, u64) {
    let kernel = app.kernel();
    let fact = kernel
        .remember(
            Uuid::now_v7(),
            FactClass::Personal,
            Scope::Global,
            "private-marker".into(),
        )
        .await
        .unwrap();
    let open = app.prepare_session(options).await.unwrap();
    assert!(!open.disclose_memory);
    let id = kernel.open(open).await.unwrap();
    kernel
        .revise(
            Uuid::now_v7(),
            fact.id,
            Some(fact.revision),
            "private-marker-edited".into(),
        )
        .await
        .unwrap();
    let through = turn(kernel, id, 0, "I like tea.").await;
    assert_eq!(chat.request_count(), 2);
    for request in chat.requests() {
        assert!(["recall", "zoom", "remember"]
            .iter()
            .all(|name| !offered(&request, name)));
        let system = request.system.unwrap();
        assert!(!system.contains("private-marker"));
        assert!(request
            .messages
            .iter()
            .all(|m| !m.text_estimate().contains("private-marker")));
    }
    assert!(matches!(
        results(kernel, id, 1).await.as_slice(),
        [ToolResult::Err(_)]
    ));
    let rows = kernel.watch(id, None).next().await.unwrap().records;
    assert!(!rows.iter().any(|r| matches!(
        r.entry,
        Entry::Context {
            kind: ContextKind::MemoryDelta,
            ..
        }
    )));
    (id, through)
}

#[tokio::test]
async fn incognito_chat_neither_reads_nor_learns() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = config();
    cfg["llm"]["routing"]["memory"] = json!({"model":"other/fixture"});
    cfg["llm"]["memoryInference"] = json!({"trustedOwners":["other"]});
    let paths = fixture(&dir, cfg);
    let chat = recall_attempt();
    let distiller = MockModel::default();
    let app = start_with_routes(&paths, &chat, &distiller).await;
    let (id, _) = chat_without_disclosure(
        &app,
        &chat,
        SessionOptions {
            memory: SessionMemory::Off,
            ..Default::default()
        },
    )
    .await;
    assert!(chat.requests().iter().all(|request| !request
        .system
        .as_deref()
        .unwrap()
        .contains("call recall")));
    assert_no_memory_upkeep(&app, id, &distiller).await;
    app.shutdown().await.unwrap();

    let reopened = start(&paths, &distiller).await;
    assert_no_memory_upkeep(&reopened, id, &distiller).await;
    reopened.shutdown().await.unwrap();
}

#[tokio::test]
async fn untrusted_pinned_chat_has_no_disclosure_but_trusted_upkeep_still_distills() {
    let dir = tempfile::tempdir().unwrap();
    let paths = fixture(&dir, config());
    let chat = recall_attempt();
    let distiller = MockModel::from_stream_turns([vec![Mock::text(
        r#"{"changes":[{"op":"add","class":"personal","text":"tea","sources":[1]}]}"#,
    )]]);
    let app = start_with_routes(&paths, &distiller, &chat).await;
    let sentinel = "workspace-only-marker";
    fs::write(app.workspace().join("AGENTS.md"), sentinel).unwrap();
    let kernel = app.kernel();
    let (id, through) = chat_without_disclosure(
        &app,
        &chat,
        SessionOptions {
            agent: SessionAgent::Pinned {
                reasoning_effort: None,
                model: "other/fixture",
            },
            ..Default::default()
        },
    )
    .await;
    let summary = kernel.head(id).await.unwrap();
    assert!(summary
        .head
        .spec
        .features
        .contains_feature_id(KNOWLEDGE_MEMORY));
    assert!(!summary.head.spec.disclose_memory && summary.head.owner_card.is_none());
    let mut upkeep = MemoryUpkeep::new(
        app.router.clone(),
        Arc::new(ToolRegistry::new()),
        Default::default(),
    );
    upkeep
        .run_once(kernel, summary.last_activity_ms + 11 * 60_000)
        .await
        .unwrap();
    assert_eq!(distiller.request_count(), 1);
    assert!(chat.requests()[0]
        .system
        .as_deref()
        .unwrap()
        .contains(sentinel));
    for request in distiller.requests() {
        assert!(!serde_json::to_string(&request).unwrap().contains(sentinel));
    }
    assert_eq!(kernel.distilled_through(id).await.unwrap(), through);
    assert!(kernel
        .memories(None, None, 10)
        .await
        .unwrap()
        .memories
        .iter()
        .any(|f| f.text == "tea" && f.tier == Tier::Observed));
    app.shutdown().await.unwrap();
}

#[tokio::test]
async fn zoom_pages_redact_before_splitting_and_recheck_expiry_and_purge() {
    let dir = tempfile::tempdir().unwrap();
    let paths = fixture(&dir, config());
    let model = MockModel::from_stream_turns([vec![Mock::text("ok")], vec![Mock::text("ok")]]);
    let app = start(&paths, &model).await;
    let kernel = app.kernel();
    let source = kernel
        .open(app.prepare_session(Default::default()).await.unwrap())
        .await
        .unwrap();
    let first = turn(
        kernel,
        source,
        0,
        &format!("{}tail-marker", "茶".repeat(600)),
    )
    .await;
    let end = turn(
        kernel,
        source,
        first,
        &format!("{}password=secret-value", "x".repeat(1800)),
    )
    .await;
    let proposal = |seq, text: &str| DistilledChange::Add {
        class: FactClass::Personal,
        text: text.into(),
        sources: vec![seq],
    };
    let ids = kernel
        .distill(Distillation {
            session: source,
            from: 0,
            through: end,
            changes: vec![proposal(1, "purge-marker"), proposal(first + 1, "redacted")],
        })
        .await
        .unwrap()
        .changed;
    kernel
        .confirm(Uuid::now_v7(), ids[0], 1, None)
        .await
        .unwrap();
    let live = kernel
        .open(app.prepare_session(Default::default()).await.unwrap())
        .await
        .unwrap();
    app.shutdown().await.unwrap();

    let zoom =
        |id, fact: Uuid, page| Mock::tool_call(id, "zoom", json!({"fact_id":fact,"page":page}));
    let recall = || Mock::tool_call("find", "recall", json!({"query":"purge"}));
    let model = MockModel::from_stream_turns([
        vec![
            zoom("first", ids[0], 0),
            zoom("second", ids[0], 1),
            zoom("safe", ids[1], 0),
        ],
        vec![Mock::text("ok")],
        vec![zoom("expired", ids[0], 0), recall()],
        vec![Mock::text("ok")],
        vec![zoom("purged", ids[0], 0), recall()],
        vec![Mock::text("ok")],
    ]);
    let app = start(&paths, &model).await;
    let kernel = app.kernel();
    let before = turn(kernel, live, 0, "evidence").await;
    let outputs = results(kernel, live, 1).await;
    assert!(outputs.iter().all(|r| r.text().len() <= MAX_ZOOM_BYTES));
    assert!(outputs[0].text().contains('茶') && !outputs[0].text().contains("tail-marker"));
    assert!(outputs[1].text().contains("tail-marker"));
    assert!(outputs[2].text().ends_with(SENSITIVE_ITEM_WITHHELD));
    let version = kernel.head(source).await.unwrap().version;
    kernel.expire_session(source, version).await.unwrap();
    let after = turn(kernel, live, before, "expired").await;
    let outputs = results(kernel, live, 2).await;
    assert!(outputs[0].text().contains("source expired"));
    assert!(outputs[1].text().contains("source_expired=true"));
    let preview = kernel.purge(source, None).await.unwrap();
    kernel.purge(source, Some(preview.digest)).await.unwrap();
    turn(kernel, live, after, "purged").await;
    let outputs = results(kernel, live, 3).await;
    assert_eq!(outputs[0].text(), "NotFound");
    assert_eq!(outputs[1].text(), "No matches.");
    let requests = model.requests();
    assert!(requests[0]
        .system
        .as_deref()
        .unwrap()
        .contains("purge-marker"));
    assert!(!requests[4]
        .system
        .as_deref()
        .unwrap()
        .contains("purge-marker"));
    let rows = kernel
        .watch(live, Some(after))
        .next()
        .await
        .unwrap()
        .records;
    assert!(rows.iter().any(
        |r| matches!(&r.entry, Entry::Context { kind: ContextKind::MemoryDelta, text }
        if text.contains("Withdrawn") && !text.contains("purge-marker"))
    ));
    app.shutdown().await.unwrap();
}

#[tokio::test]
async fn cold_forks_cannot_redisclose_memory_entries_to_another_project_untrusted_route_or_incognito(
) {
    let dir = tempfile::tempdir().unwrap();
    let paths = fixture(&dir, config());
    let model = MockModel::from_stream_turns([
        vec![Mock::tool_call("look", "recall", json!({"query":"orchid"}))],
        vec![Mock::text("done")],
        vec![Mock::text("ok")],
        vec![Mock::text("ok")],
        vec![Mock::text("ok")],
    ]);
    let app = start(&paths, &model).await;
    let kernel = app.kernel();
    let mut open = app.prepare_session(Default::default()).await.unwrap();
    open.project = Some("garden".into());
    let parent = kernel.open(open).await.unwrap();
    kernel
        .remember(
            Uuid::now_v7(),
            FactClass::Project,
            Scope::Project("garden".into()),
            "orchid-marker".into(),
        )
        .await
        .unwrap();
    let through = turn(kernel, parent, 0, "check").await;
    let other = app.prepare_session(Default::default()).await.unwrap();
    let mut untrusted = app
        .prepare_session(SessionOptions {
            agent: SessionAgent::Pinned {
                reasoning_effort: None,
                model: "other/fixture",
            },
            ..Default::default()
        })
        .await
        .unwrap();
    untrusted.project = Some("garden".into());
    let mut incognito = app
        .prepare_session(SessionOptions {
            memory: SessionMemory::Off,
            ..Default::default()
        })
        .await
        .unwrap();
    incognito.project = Some("garden".into());
    for next in [untrusted, other, incognito] {
        let fork = kernel.fork_with(parent, through, next).await.unwrap();
        turn(kernel, fork, through, "continue").await;
        // Owner audit history remains intact even where the route cannot see it.
        assert!(results(kernel, fork, 1).await[0]
            .text()
            .contains("orchid-marker"));
    }
    let requests = model.requests();
    assert_eq!(requests.len(), 5);
    assert!(requests[1]
        .messages
        .last()
        .unwrap()
        .text_estimate()
        .contains("orchid-marker"));
    for request in &requests[2..] {
        assert!(!request.system.as_deref().unwrap().contains("orchid-marker"));
        assert!(request
            .messages
            .iter()
            .all(|m| !m.text_estimate().contains("orchid-marker")));
    }
    app.shutdown().await.unwrap();
}

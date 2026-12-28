use super::*;
use crate::{llm::providers::mock::MockModel, mcp::client::testing::echo_server};
use miumiu_core::{
    alignment::{FactClass, Scope},
    permission::{Asked, InteractionMode, RuntimeMode},
    session::BlobRef,
};
use serde_json::{json, Value};
use std::{fs, time::Duration};
use tokio::time::timeout;
use uuid::Uuid;

mod wire;

fn config() -> Value {
    let route = json!({"provider":"openai","model":"fixture"});
    json!({
        "standingOrders":["Write short answers."],
        "harnesses":{
            "review":{"kind":"acp","command":"unused","modes":{"plan":"plan"}},
            "code":{"kind":"codex","command":"unused"}
        },
        "llm":{
            "providers":{"openai":{"apiKey":"fixture"},"anthropic":{"apiKey":"fixture"}},
            "routing":{"chat":route,"general":route}
        }
    })
}

fn fixture(dir: &tempfile::TempDir, config: Value) -> RuntimePaths {
    let paths = RuntimePaths::resolve(dir.path().join("data").to_str().unwrap());
    paths.bootstrap_directories().unwrap();
    fs::write(&paths.config, config.to_string()).unwrap();
    let catalog = ["openai", "anthropic"].map(|provider| {
        json!({
            "provider":provider, "id":"fixture","name":"Offline model",
            "limit":{"context":128000,"output":4096},
            "capabilities":{"tools":true,"reasoning":true,"attachment":false,
                "modalities":{"input":["text"],"output":["text"]}}
        })
    });
    fs::write(&paths.catalog, serde_json::to_vec(&catalog).unwrap()).unwrap();
    paths
}

async fn start(paths: &RuntimePaths, model: &MockModel) -> Composition {
    let model = model.clone();
    let connect: ConnectModel = Arc::new(move |_, _| Ok(Arc::new(model.clone())));
    Composition::start_with_providers(
        paths,
        [
            (ProviderId::OpenAi, connect.clone()),
            (ProviderId::Anthropic, connect),
        ],
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn tracked_writers_drain_before_the_kernel_and_mcp_disconnect() {
    let dir = tempfile::tempdir().unwrap();
    let peer = echo_server().await;
    let mut cfg = config();
    cfg["llm"] = json!({"providers":{},"routing":{}});
    cfg["mcp"] = json!({"servers":{"loopback":{"url":peer.url}}});
    let paths = fixture(&dir, cfg);
    let app = Composition::start(&paths).await.unwrap();
    assert!(Path::new(&paths.store_dir).join("version").exists());
    let stores: Vec<_> = fs::read_dir(&paths.state_dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.is_dir())
        .collect();
    assert_eq!(stores, [Path::new(&paths.store_dir)]);
    let era = app.kernel().era().clone();
    let manager = app.mcp.manager.clone();
    assert_eq!(manager.list_tools().await.len(), 1);
    assert!(
        Composition::start(&paths).await.is_err(),
        "lease must be exclusive"
    );

    let open = app
        .prepare_session(SessionOptions {
            agent: SessionAgent::External("review"),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(open.mode.interaction, InteractionMode::Plan);
    let id = app.kernel().open(open).await.unwrap();
    let mut watch = app.kernel().watch(id, None);
    let mut dormant = app.kernel().inbox(None);
    let connected = manager.clone();
    let writer = app.spawn(move |stop| async move {
        stop.cancelled().await;
        assert!(watch.next().await.unwrap().head.is_some());
        assert_eq!(connected.list_tools().await.len(), 1);
    });
    let child = app.spawn(|stop| async move { stop.cancel() });
    child.await.unwrap();
    let root = app.cancellation();
    assert!(!root.is_cancelled());
    timeout(Duration::from_secs(10), app.shutdown())
        .await
        .unwrap()
        .unwrap();
    writer.await.unwrap();
    assert!(root.is_cancelled());
    assert!(dormant.next().await.is_err());
    assert!(manager.get_statuses().await.is_empty());
    let reopened = Composition::start(&paths).await.unwrap();
    assert_eq!(reopened.kernel().era(), &era);
    assert_eq!(reopened.kernel().sessions().await.unwrap().len(), 1);
    reopened.shutdown().await.unwrap();
}

#[tokio::test]
async fn startup_refuses_legacy_or_damaged_state_without_adopting_it() {
    for legacy in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let paths = fixture(&dir, json!({"llm":{"providers":{},"routing":{}}}));
        let prior = if legacy {
            Path::new(&paths.state_dir).join("content-v2")
        } else {
            Path::new(&paths.store_dir).to_owned()
        };
        fs::create_dir(&prior).unwrap();
        fs::write(prior.join("keep"), "untouched").unwrap();
        let error = Composition::start(&paths)
            .await
            .err()
            .expect("must refuse existing state");
        if legacy {
            assert!(error.to_string().contains("miumiu reset"));
            assert!(!Path::new(&paths.store_dir).exists());
        }
        assert_eq!(fs::read_to_string(prior.join("keep")).unwrap(), "untouched");
        assert!(!prior.join("version").exists());
    }
}

#[tokio::test]
async fn runtime_profile_and_route_trust_limit_builtin_cards_and_exclude_external_agents() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = config();
    cfg["maxRuntimeMode"] = json!("auto-accept-edits");
    let paths = fixture(&dir, cfg.clone());
    let model = MockModel::default();
    let app = start(&paths, &model).await;
    let fact = app
        .kernel()
        .remember(
            Uuid::now_v7(),
            FactClass::Personal,
            Scope::Global,
            "private owner text".into(),
        )
        .await
        .unwrap();
    app.kernel()
        .remember(
            Uuid::now_v7(),
            FactClass::Knowledge,
            Scope::Global,
            "unrelated knowledge".into(),
        )
        .await
        .unwrap();
    let open = app.prepare_session(Default::default()).await.unwrap();
    assert_eq!(open.mode.runtime, RuntimeMode::AutoAcceptEdits);
    let card = open.owner_card.as_deref().unwrap();
    assert!(card.contains("private owner text") && !card.contains("unrelated knowledge"));
    let frozen = BlobRef::of(card.as_bytes());
    let id = app.kernel().open(open).await.unwrap();
    let head = app.kernel().head(id).await.unwrap();
    assert_eq!(head.head.owner_card, Some(frozen));
    assert!(app.kernel().blob(id, frozen).await.is_err());
    assert!(app
        .prepare_session(SessionOptions {
            mode: Asked {
                runtime: Some(RuntimeMode::FullAccess),
                ..Default::default()
            },
            ..Default::default()
        })
        .await
        .is_err());
    assert!(app
        .prepare_session(SessionOptions {
            workspace: Some(Path::new(&paths.state_dir)),
            ..Default::default()
        })
        .await
        .is_err());
    let pinned = app
        .prepare_session(SessionOptions {
            agent: SessionAgent::Pinned {
                provider: ProviderId::Anthropic,
                model: "fixture",
            },
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(pinned.owner_card.is_none());
    let external = app
        .prepare_session(SessionOptions {
            agent: SessionAgent::External("review"),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(external.system.is_empty() && external.owner_card.is_none());
    let external_id = app.kernel().fork_with(id, 0, external).await.unwrap();
    let head = app.kernel().head(external_id).await.unwrap().head;
    assert!(head.owner_card.is_none());
    assert_eq!(head.system, BlobRef::of(b""));
    assert_eq!(head.tools, BlobRef::of(b"[]"));
    app.shutdown().await.unwrap();

    cfg["agents"] = json!({"defaultProfile":"reader","profiles":{"reader":{
        "id":"reader","revision":1,"features":[{"feature":"workspace/read"}]
    }}});
    fs::write(&paths.config, cfg.to_string()).unwrap();
    let limited = start(&paths, &model).await;
    assert_eq!(limited.kernel().memory(fact.id).await.unwrap(), fact);
    let open = limited.prepare_session(Default::default()).await.unwrap();
    assert!(open.owner_card.is_none());
    assert!(!open.system.contains("recalled memories"));
    for profile in ["unknown", "code"] {
        assert!(limited
            .prepare_session(SessionOptions {
                agent: SessionAgent::External(profile),
                ..Default::default()
            })
            .await
            .is_err());
    }
    assert_eq!(model.request_count(), 0);
    limited.shutdown().await.unwrap();
}

#[tokio::test]
async fn settings_publish_only_after_reload_and_candidates_use_the_bound_drivers() {
    let dir = tempfile::tempdir().unwrap();
    let paths = fixture(&dir, config());
    let app = start(&paths, &MockModel::default()).await;
    let mut revisions = app.settings_revision();
    let generation = app.registry().generation();
    assert!(app.update_settings(|| Err::<(), _>("rejected")).is_err());
    assert!(!revisions.has_changed().unwrap());
    app.update_settings(|| app.reload_providers(true)).unwrap();
    assert_eq!(*revisions.borrow_and_update(), 1);
    assert!(app.registry().generation() > generation);
    assert!(app
        .candidates()
        .any(|(id, modes)| id == "review" && modes == DriverModes::PlanOnly));
    assert!(app
        .session_workspace(Some(Path::new(&paths.state_dir)))
        .is_err());
    assert!(app.session_workspace(Some(Path::new("/"))).is_err());
    app.shutdown().await.unwrap();
}

mod profiles;

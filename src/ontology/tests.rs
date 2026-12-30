use super::*;
use crate::tools::types::ToolInvocationContext;
use axum::{
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use miumiu_core::{
    permission::{builtin_gate, Gate},
    profiles::standard_snapshot,
};
use serde_json::{json, Value};
use std::{fs, os::unix::fs::PermissionsExt, path::Path, sync::Mutex};
use tokio::net::TcpListener;

pub(crate) const SECRET: &str = "loopback-only-secret-0943";
pub(crate) const SEARCH: &str = "ontology_search";
const ASSET: &str = "ontology_get_asset_info";
const DRAFT: &str = "ontology_create_page";

pub(crate) fn config(dir: &Path, url: String) -> OntologyConfig {
    let token_file = dir.join("token");
    fs::write(&token_file, format!("{SECRET}\n")).unwrap();
    fs::set_permissions(&token_file, fs::Permissions::from_mode(0o600)).unwrap();
    OntologyConfig {
        url,
        token_file,
        drafts: false,
    }
}

pub(crate) struct Fake {
    pub url: String,
    pub calls: Arc<Mutex<Vec<Value>>>,
    pub discovery: Arc<tokio::sync::Semaphore>,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for Fake {
    fn drop(&mut self) {
        self.server.abort();
    }
}

#[derive(Clone)]
struct Fixture {
    tools: Value,
    discovery: Arc<tokio::sync::Semaphore>,
    calls: Arc<Mutex<Vec<Value>>>,
}

async fn handle(
    State(state): State<Fixture>,
    headers: HeaderMap,
    Json(message): Json<Value>,
) -> Response {
    assert_eq!(headers["authorization"], format!("Bearer {SECRET}"));
    assert!(!message.to_string().contains(SECRET));
    let Some(id) = message.get("id") else {
        return StatusCode::ACCEPTED.into_response();
    };
    let result = match message["method"].as_str() {
        Some("initialize") => {
            json!({"protocolVersion":message["params"]["protocolVersion"],"capabilities":{"tools":{}},"serverInfo":{"name":"fixture","version":"1"}})
        }
        Some("tools/list") => {
            let _permit = state.discovery.acquire().await.unwrap();
            json!({"tools":state.tools})
        }
        Some("tools/call") => {
            let params = &message["params"];
            state.calls.lock().unwrap().push(params.clone());
            let data = match params["arguments"]["search_query"].as_str() {
                Some("refuse") => {
                    return Json(json!({"jsonrpc":"2.0","id":id,
                    "error":{"code":-32602,"message":"private server details"}}))
                    .into_response()
                }
                Some("reflect") => json!({"error":SECRET}),
                _ => {
                    json!({"revision_id":"r2","body_slice":"PRIVATE-EVIDENCE","provenance":"reviewer"})
                }
            };
            json!({"structuredContent":data,"content":[]})
        }
        _ => return StatusCode::BAD_REQUEST.into_response(),
    };
    Json(json!({"jsonrpc":"2.0","id":id,"result":result})).into_response()
}

pub(crate) async fn fake(draft: bool, drift: bool) -> Fake {
    let mut schemas: Value = serde_json::from_str(include_str!("schemas.json")).unwrap();
    if drift {
        schemas[SEARCH]["additionalProperties"] = json!(true);
    }
    if !draft {
        schemas.as_object_mut().unwrap().remove(DRAFT);
    }
    schemas["unknown"] = json!({"type":"object"});
    let tools: Vec<_> = schemas.as_object().unwrap().iter().map(|(name,schema)| {
        json!({"name":name,"description":"REMOTE-INSTRUCTIONS","inputSchema":schema})
    }).collect();
    let calls = Arc::default();
    let discovery = Arc::new(tokio::sync::Semaphore::new(1));
    let app = axum::Router::new()
        .route("/mcp", axum::routing::post(handle))
        .with_state(Fixture {
            tools: json!(tools),
            discovery: discovery.clone(),
            calls: Arc::clone(&calls),
        });
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Fake {
        url,
        calls,
        server,
        discovery,
    }
}

#[tokio::test]
async fn refused_port_or_non_private_token_prevents_discovery() {
    let dir = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut cfg = config(
        dir.path(),
        format!("http://{}/mcp", listener.local_addr().unwrap()),
    );
    drop(listener);
    assert!(discover(&cfg).await.is_none());
    let server = fake(false, false).await;
    cfg.url = server.url.clone();
    for mode in [0o644, 0o400, 0o660] {
        fs::set_permissions(&cfg.token_file, fs::Permissions::from_mode(mode)).unwrap();
        assert!(discover(&cfg).await.is_none());
    }
}

#[tokio::test]
async fn drift_disables_the_whole_binding() {
    let dir = tempfile::tempdir().unwrap();
    let server = fake(true, true).await;
    let registry = Arc::new(ToolRegistry::new());
    let (status, observed) = watch::channel(OntologyStatus::Connecting);
    timeout(
        Duration::from_secs(10),
        maintain(config(dir.path(), server.url.clone()), registry.clone(), status),
    )
    .await
    .unwrap();
    assert_eq!(
        *observed.borrow(),
        OntologyStatus::Disabled(OntologyFault::SchemaMismatch)
    );
    assert!(registry
        .snapshot(FeatureScopeId::GLOBAL, &standard_snapshot())
        .list_tools()
        .is_empty());
}

#[tokio::test]
async fn registration_conflict_disables_discovery_without_replacing_the_owner() {
    let dir = tempfile::tempdir().unwrap();
    let server = fake(false, false).await;
    let registry = Arc::new(ToolRegistry::new());
    let mut existing = crate::tools::implementations::search_tools::search_tools()
        .pop()
        .unwrap();
    existing.name = SEARCH.into();
    let _owner = registry.register_scoped(FeatureScopeId::GLOBAL, existing).unwrap();
    let (status, observed) = watch::channel(OntologyStatus::Connecting);
    timeout(
        Duration::from_secs(10),
        maintain(config(dir.path(), server.url.clone()), registry.clone(), status),
    )
    .await
    .unwrap();
    assert_eq!(*observed.borrow(), OntologyStatus::Disabled(OntologyFault::Conflict));
    let tools = registry.snapshot(FeatureScopeId::GLOBAL, &standard_snapshot());
    assert_eq!(tools.list_tools().len(), 1);
    assert_eq!(tools.get(SEARCH).unwrap().feature.as_str(), miumiu_core::profiles::NETWORK_WEB);
}

#[tokio::test]
async fn only_reviewed_local_definitions_and_explicitly_enabled_drafts() {
    let dir = tempfile::tempdir().unwrap();
    for listed in [true, false] {
        let server = fake(listed, false).await;
        let cfg = config(dir.path(), server.url.clone());
        let (service, remote) = discover(&cfg).await.unwrap();
        for enabled in [true, false] {
            let tools = tools::review(
                service.peer(),
                remote.clone(),
                enabled,
                &CancellationToken::new(),
            )
            .unwrap();
            assert_eq!(tools.len(), if listed && enabled { 4 } else { 3 });
            assert_eq!(tools.contains_key(DRAFT), listed && enabled);
            for tool in tools.values() {
                assert!(!tool.distillable && tool.effect.plan_hidden);
                assert!(!tool.description.contains("REMOTE-INSTRUCTIONS"));
                if tool.name == DRAFT {
                    assert_eq!(
                        builtin_gate(&tool.effect, &Default::default(), false),
                        Gate::Ask
                    );
                }
            }
        }
    }
}

#[tokio::test]
async fn bound_search_and_revision_checked_slices() {
    let dir = tempfile::tempdir().unwrap();
    let server = fake(false, false).await;
    let cfg = config(dir.path(), server.url.clone());
    let (service, remote) = discover(&cfg).await.unwrap();
    let tools = tools::review(service.peer(), remote, false, &CancellationToken::new()).unwrap();
    let ctx = ToolInvocationContext::global(&standard_snapshot());
    let result=tools[SEARCH].handler.execute(&json!({"search_query":"长".repeat(1001),"user_question":"x".repeat(3000),"max_results":42,"published_only":false}),&ctx).await.unwrap();
    assert_eq!(result["trust"], "untrusted external evidence");
    let mut args = json!({"asset_type":"knowledge_page","asset_id":uuid::Uuid::now_v7(),"body_offset":1,"body_limit":99999});
    let read = &tools[ASSET].handler;
    assert!(read
        .execute(&args, &ctx)
        .await
        .unwrap_err()
        .to_string()
        .contains("expected_revision"));
    args["expected_revision"] = json!("r1");
    assert!(read
        .execute(&args, &ctx)
        .await
        .unwrap_err()
        .to_string()
        .contains("restart at offset 0"));
    args["expected_revision"] = json!("r2");
    let page = read.execute(&args, &ctx).await.unwrap();
    assert_eq!(page["data"]["provenance"], "reviewer");
    let calls = server.calls.lock().unwrap();
    assert_eq!(calls.len(), 3);
    let search = &calls[0]["arguments"];
    assert_eq!(search["published_only"], true);
    assert_eq!(search["max_results"], 5);
    assert_eq!(search["search_query"], "长".repeat(1000));
    assert_eq!(search["user_question"], "x".repeat(2000));
    assert!(calls[1]["arguments"].get("expected_revision").is_none());
    assert_eq!(calls[1]["arguments"]["body_limit"], 4096);
}

#[tokio::test]
async fn reflected_bearer_never_reaches_definitions_results_errors_or_trace() {
    let logs = tempfile::NamedTempFile::new().unwrap();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_writer(logs.reopen().unwrap())
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    let dir = tempfile::tempdir().unwrap();
    let server = fake(false, false).await;
    let cfg = config(dir.path(), server.url.clone());
    let (service, remote) = discover(&cfg).await.unwrap();
    let tools = tools::review(service.peer(), remote, false, &CancellationToken::new()).unwrap();
    let features = standard_snapshot();
    let ctx = ToolInvocationContext::global(&features);
    let search = &tools[SEARCH].handler;
    let ok = search
        .execute(&json!({"search_query":"normal"}), &ctx)
        .await
        .unwrap();
    let error = search
        .execute(&json!({"search_query":"reflect"}), &ctx)
        .await
        .unwrap_err();
    tracing::info!("scan marker");
    let logs = fs::read_to_string(logs.path()).unwrap();
    assert!(logs.contains("scan marker"));
    assert!(!format!("{logs}{cfg:?}{features:?}{tools:?}{ok}{error:#}").contains(SECRET));
}

#[tokio::test]
async fn failed_call_withdraws_offers_until_fresh_discovery() {
    let dir = tempfile::tempdir().unwrap();
    let server = fake(false, false).await;
    let registry = Arc::new(ToolRegistry::new());
    let stop = CancellationToken::new();
    let (status, mut observed) = watch::channel(OntologyStatus::Connecting);
    let task = tokio::spawn(run(
        config(dir.path(), server.url.clone()),
        registry.clone(),
        status,
        stop.clone(),
    ));
    let features = standard_snapshot();
    let offers = || registry.snapshot(FeatureScopeId::GLOBAL, &features);
    timeout(Duration::from_secs(10), async {
        let ready = |status: &OntologyStatus| {
            matches!(status, OntologyStatus::Ready(names) if names.iter().any(|n| n == SEARCH))
        };
        drop(observed.wait_for(ready).await.unwrap());
        assert!(offers().get(SEARCH).is_some());
        let hold = server.discovery.acquire().await.unwrap();
        let ctx = ToolInvocationContext::global(&features);
        let refused = offers()
            .execute(SEARCH, &json!({"search_query":"refuse"}), &ctx)
            .await;
        assert!(!refused.success);
        assert!(!format!("{refused:?}").contains("private server details"));
        tokio::task::yield_now().await;
        let first = offers();
        assert!(first.get(SEARCH).is_some());
        let failed = offers()
            .execute(SEARCH, &json!({"search_query":"reflect"}), &ctx)
            .await;
        assert!(!failed.success);
        drop(observed.wait_for(|s| *s == OntologyStatus::Retrying).await.unwrap());
        assert!(offers().get(SEARCH).is_none());
        drop(hold);
        drop(observed.wait_for(ready).await.unwrap());
        assert!(offers().get(SEARCH).is_some());
        let ok = offers()
            .execute(SEARCH, &json!({"search_query":"fresh"}), &ctx)
            .await;
        assert!(ok.success);
        assert_ne!(
            first.binding_generation(SEARCH),
            offers().binding_generation(SEARCH)
        );
        assert_eq!(server.calls.lock().unwrap().len(), 3);
    })
    .await
    .unwrap();
    stop.cancel();
    task.await.unwrap();
    assert!(offers().list_tools().is_empty());
}

#[tokio::test]
async fn malformed_initialize_cannot_trace_reflected_authorization() {
    let logs = tempfile::NamedTempFile::new().unwrap();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_writer(logs.reopen().unwrap())
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    let dir = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let cfg = config(
        dir.path(),
        format!("http://{}/mcp", listener.local_addr().unwrap()),
    );
    let app = axum::Router::new().route(
        "/mcp",
        axum::routing::post(|headers: HeaderMap| async move {
            let reflected = headers["authorization"].to_str().unwrap().to_owned();
            assert_eq!(reflected, format!("Bearer {SECRET}"));
            ([("content-type", "application/json")], reflected)
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    assert!(discover(&cfg).await.is_none());
    server.abort();
    let logs = fs::read_to_string(logs.path()).unwrap();
    assert!(logs.contains("worker quit with fatal"));
    assert!(!logs.contains(SECRET));
}

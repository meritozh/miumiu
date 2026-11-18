//! Authenticated HTTP adapter; the WorkRuntime owns durable admission.
use super::work_wire::*;
use crate::{runtime::chat_runtime::Runtime, work::*};
use axum::{
    extract::{DefaultBodyLimit, Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use miumiu_core::WorkId;
use serde::Serialize;
use serde_json::json;
use std::sync::Arc;

pub(super) fn routes() -> Router<Arc<Runtime>> {
    Router::new()
        .route("/v1/work-items", get(list).post(create))
        .route("/v1/sessions/{session}/goals", get(goals))
        .route("/v1/work-items/changes", get(changes))
        .route("/v1/work-items/summaries", get(summaries))
        .route("/v1/work-operations/{operation}", get(operation_status))
        .route("/v1/work-notifications", get(notifications))
        .route("/v1/work-notifications/read", post(read_notifications))
        .route("/v1/attention", get(pending_attention))
        .route("/v1/work-items/{id}", get(show))
        .route("/v1/work-items/{id}/detail", get(detail))
        .route("/v1/work-items/{id}/runs/{run}", get(execution_detail))
        .route("/v1/work-items/{id}/commands", post(command))
        .route("/v1/work-items/{id}/events", get(events))
        .route("/v1/work-items/{id}/inputs", get(inputs))
        .route("/v1/work-items/{id}/attention", get(attention))
        .route("/v1/work-items/{id}/deliveries", get(deliveries))
        .route("/v1/work-items/{id}/deliveries/{version}", get(delivery))
        .route(
            "/v1/work-items/{id}/attention/{attention}",
            get(attention_version),
        )
        .route("/v1/work-items/{id}/cycles", get(cycles))
        .route("/v1/work-items/{id}/artifacts", get(artifacts))
        .route("/v1/work-items/{id}/artifacts/{artifact}", get(artifact))
        .route("/v1/work-items/{id}/content", post(content))
        .route("/v1/work-items/{id}/content/text", post(content_text))
        .route(
            "/v1/work-items/{id}/content/metadata",
            post(content_metadata),
        )
        .layer(DefaultBodyLimit::max(MAX_COMMAND_BYTES))
}

pub(super) fn failure(error: WorkError) -> Response {
    let (status, code) = match &error {
        WorkError::NotFound => (StatusCode::NOT_FOUND, "not_found"),
        WorkError::FeatureUnavailable => (StatusCode::NOT_IMPLEMENTED, "feature_unavailable"),
        WorkError::Unauthorized => (StatusCode::FORBIDDEN, "unauthorized"),
        WorkError::RevisionConflict { .. } => (StatusCode::CONFLICT, "revision_conflict"),
        WorkError::IdempotencyConflict => (StatusCode::CONFLICT, "idempotency_conflict"),
        WorkError::LimitExceeded => (StatusCode::PAYLOAD_TOO_LARGE, "limit_exceeded"),
        WorkError::CommitUnknown { .. } => (StatusCode::SERVICE_UNAVAILABLE, "commit_unknown"),
        WorkError::Busy => (StatusCode::SERVICE_UNAVAILABLE, "busy"),
        WorkError::Storage(_) | WorkError::Corrupt(_) | WorkError::UnsupportedSchema(_) => {
            (StatusCode::INTERNAL_SERVER_ERROR, "storage_error")
        }
        WorkError::SourceUnavailable(_)
        | WorkError::Blocked(_)
        | WorkError::BudgetExhausted
        | WorkError::UsageUncertain
        | WorkError::StaleExecution => (StatusCode::CONFLICT, "work_blocked"),
        _ => (StatusCode::BAD_REQUEST, "invalid_command"),
    };
    let mut body = json!({"error":error.to_string(),"code":code});
    if let WorkError::RevisionConflict { expected, actual } = error {
        body["expected_revision"] = expected.into();
        body["current_revision"] = actual.into();
    }
    (status, Json(body)).into_response()
}

async fn execute<T: Serialize + Send + 'static>(
    runtime: Arc<Runtime>,
    call: impl FnOnce(&WorkRuntime) -> WorkResult<T> + Send + 'static,
) -> Response {
    let work = match runtime.work() {
        Ok(work) => work.clone(),
        Err(error) => return failure(error),
    };
    let owner = work.clone();
    // A blocking lease survives request cancellation and is drained by shutdown.
    match work
        .blocking(move || call(&owner).map_err(Into::into))
        .await
    {
        Ok(value) => Json(value).into_response(),
        Err(error) => match error.downcast::<WorkError>() {
            Ok(error) => failure(error),
            Err(error) => {
                tracing::error!(%error, "work request failed");
                failure(WorkError::Corrupt("work request failed".into()))
            }
        },
    }
}
fn request_id(headers: &HeaderMap) -> WorkResult<()> {
    let id = headers
        .get(super::protocol::DAEMON_REQUEST_ID_HEADER)
        .and_then(|v| v.to_str().ok())
        .ok_or(WorkError::Invalid("missing x-miumiu-request-id"))?;
    super::memory_wire::validate_request_id(id)
        .map_err(|_| WorkError::Invalid("invalid x-miumiu-request-id"))
}
async fn execute_bound<T: Serialize + Send + 'static>(
    runtime: Arc<Runtime>,
    headers: &HeaderMap,
    call: impl FnOnce(&WorkRuntime) -> WorkResult<T> + Send + 'static,
) -> Response {
    let binding = match headers
        .get(WORK_STORE_HEADER)
        .map(|value| serde_json::from_slice::<WorkStoreBinding>(value.as_bytes()))
        .transpose()
    {
        Ok(binding) => binding,
        Err(_) => return failure(WorkError::Invalid("invalid work store binding")),
    };
    execute(runtime, move |work| {
        if let Some(binding) = binding {
            let sync = work.sync()?;
            if sync.store_identity != binding.store_identity
                || sync.change_cursor < binding.minimum_change_cursor
            {
                return Err(WorkError::Blocked(
                    "工作存储或历史已变化，请重新核对当前工作",
                ));
            }
        }
        call(work)
    })
    .await
}
async fn create(
    State(runtime): State<Arc<Runtime>>,
    headers: HeaderMap,
    body: Result<Json<WorkCreateRequest>, axum::extract::rejection::JsonRejection>,
) -> Response {
    if let Err(error) = request_id(&headers) {
        return failure(error);
    }
    let Json(body) = match body {
        Ok(body) => body,
        Err(error) => {
            return (
                error.status(),
                Json(json!({"error":error.body_text(),"code":"invalid_body"})),
            )
                .into_response()
        }
    };
    let features = runtime.feature_snapshot().clone();
    execute_bound(runtime, &headers, move |work| work.create(features, body)).await
}
async fn command(
    State(runtime): State<Arc<Runtime>>,
    Path(id): Path<WorkId>,
    headers: HeaderMap,
    body: Result<Json<WorkCommandRequest>, axum::extract::rejection::JsonRejection>,
) -> Response {
    if let Err(error) = request_id(&headers) {
        return failure(error);
    }
    let Json(body) = match body {
        Ok(body) => body,
        Err(error) => {
            return (
                error.status(),
                Json(json!({"error":error.body_text(),"code":"invalid_body"})),
            )
                .into_response()
        }
    };
    let features = runtime.feature_snapshot().clone();
    execute_bound(runtime, &headers, move |work| {
        work.command(features, id, body)
    })
    .await
}
async fn show(State(runtime): State<Arc<Runtime>>, Path(id): Path<WorkId>) -> Response {
    execute(runtime, move |work| work.query(WorkQuery::Get(id))).await
}

async fn summaries(
    State(runtime): State<Arc<Runtime>>,
    Query(query): Query<ListQuery>,
) -> Response {
    execute(runtime, move |work| {
        work.summaries(query.phase, query.after, query.limit)
    })
    .await
}
async fn detail(State(runtime): State<Arc<Runtime>>, Path(id): Path<WorkId>) -> Response {
    let features = runtime.feature_snapshot().clone();
    execute(runtime, move |work| work.detail(id, &features)).await
}
async fn operation_status(
    State(runtime): State<Arc<Runtime>>,
    Path(operation): Path<mmdb::native_memory::OperationId>,
) -> Response {
    execute(runtime, move |work| work.operation_status(operation)).await
}
async fn notifications(
    State(runtime): State<Arc<Runtime>>,
    Query(query): Query<NotificationQuery>,
) -> Response {
    execute(runtime, move |work| {
        work.notifications(query.unread, query.after.as_deref(), query.limit)
    })
    .await
}
async fn read_notifications(
    State(runtime): State<Arc<Runtime>>,
    headers: HeaderMap,
    Json(body): Json<ReadNotifications>,
) -> Response {
    if let Err(error) = request_id(&headers) {
        return failure(error);
    }
    execute_bound(runtime, &headers, move |work| work.read_notifications(body)).await
}
async fn delivery(
    State(runtime): State<Arc<Runtime>>,
    Path((id, version)): Path<(WorkId, u64)>,
) -> Response {
    execute(runtime, move |work| work.delivery(id, version)).await
}
async fn attention_version(
    State(runtime): State<Arc<Runtime>>,
    Path((id, attention)): Path<(WorkId, u64)>,
) -> Response {
    execute(runtime, move |work| work.attention_version(id, attention)).await
}
async fn goals(
    State(runtime): State<Arc<Runtime>>,
    Path(session): Path<String>,
    Query(q): Query<ListQuery>,
) -> Response {
    if q.phase.is_some() {
        return failure(WorkError::Invalid("goals does not accept phase"));
    }
    let features = runtime.feature_snapshot().clone();
    execute(runtime, move |w| {
        w.session_goals(
            &session,
            q.after.as_deref(),
            if q.limit == 0 { 16 } else { q.limit },
            &features,
        )
    })
    .await
}
async fn list(State(runtime): State<Arc<Runtime>>, Query(query): Query<ListQuery>) -> Response {
    execute(runtime, move |work| {
        work.query(WorkQuery::List {
            phase: query.phase,
            after: query.after,
            limit: query.limit,
        })
    })
    .await
}
async fn artifacts(
    State(runtime): State<Arc<Runtime>>,
    Path(id): Path<WorkId>,
    Query(query): Query<ListQuery>,
) -> Response {
    if query.phase.is_some() {
        return failure(WorkError::Invalid("artifacts does not accept phase"));
    }
    execute(runtime, move |work| {
        work.artifacts(id, query.after.as_deref(), query.limit)
    })
    .await
}
async fn pending_attention(
    State(runtime): State<Arc<Runtime>>,
    Query(query): Query<ListQuery>,
) -> Response {
    if query.phase.is_some() {
        return failure(WorkError::Invalid("attention does not accept phase"));
    }
    execute(runtime, move |work| {
        work.query(WorkQuery::PendingAttention {
            after: query.after,
            limit: query.limit,
        })
    })
    .await
}
async fn changes(
    State(runtime): State<Arc<Runtime>>,
    Query(query): Query<SequenceQuery>,
) -> Response {
    execute(runtime, move |work| {
        work.query(WorkQuery::Changes {
            after: query.after,
            limit: query.limit,
        })
    })
    .await
}
async fn execution_detail(
    State(runtime): State<Arc<Runtime>>,
    Path((id, run)): Path<(WorkId, String)>,
    Query(query): Query<SequenceQuery>,
) -> Response {
    let coordinator = runtime.harness().clone();
    execute(runtime, move |work| {
        let detail = work.execution_detail(id, &run, query.after, query.limit)?;
        let harness = coordinator
            .ledger()
            .snapshot(&run)
            .and_then(|s| s.map(super::harness::HarnessRunView::project).transpose())
            .map_err(|e| WorkError::Corrupt(e.to_string()))?;
        Ok(WorkExecutionView { detail, harness })
    })
    .await
}
macro_rules! sequence_endpoint {
    ($name:ident, $variant:ident) => {
        async fn $name(
            State(runtime): State<Arc<Runtime>>,
            Path(id): Path<WorkId>,
            Query(query): Query<SequenceQuery>,
        ) -> Response {
            execute(runtime, move |work| {
                work.query(WorkQuery::$variant {
                    work_id: id,
                    after: query.after,
                    limit: query.limit,
                })
            })
            .await
        }
    };
}
sequence_endpoint!(events, Events);
sequence_endpoint!(inputs, Inputs);
sequence_endpoint!(attention, Attention);
sequence_endpoint!(deliveries, Deliveries);
sequence_endpoint!(cycles, Cycles);
async fn artifact(
    State(runtime): State<Arc<Runtime>>,
    Path((id, artifact)): Path<(WorkId, String)>,
    Query(query): Query<ArtifactQuery>,
) -> Response {
    execute(runtime, move |work| {
        let record = work.artifact(id, &artifact, query.version)?;
        let page = work.read(id, &record.pin, query.offset, query.limit)?;
        Ok(ArtifactResponse { record, page })
    })
    .await
}
async fn content(
    State(runtime): State<Arc<Runtime>>,
    Path(id): Path<WorkId>,
    Json(body): Json<ContentRequest>,
) -> Response {
    execute(runtime, move |work| {
        work.read(id, &body.pin, body.offset, body.limit)
    })
    .await
}
async fn content_text(
    State(runtime): State<Arc<Runtime>>,
    Path(id): Path<WorkId>,
    Json(body): Json<ContentRequest>,
) -> Response {
    execute(runtime, move |work| {
        work.read_text(id, &body.pin, body.offset, body.limit)
    })
    .await
}
async fn content_metadata(
    State(runtime): State<Arc<Runtime>>,
    Path(id): Path<WorkId>,
    Json(pin): Json<mmdb::context::RecordPin>,
) -> Response {
    execute(runtime, move |work| work.content_record(id, &pin)).await
}

#[cfg(all(test, feature = "feature-work"))]
mod tests {
    use super::*;
    use crate::{memory::paths::RuntimePaths, runtime::config::AgentProfilesConfig};
    use mmdb::native_memory::OperationId;
    use std::time::Duration;

    pub(super) async fn setup(enabled: bool) -> (tempfile::TempDir, Arc<Runtime>) {
        let dir = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::resolve(dir.path().to_str().unwrap());
        paths.bootstrap_directories().unwrap();
        let profile = if enabled {
            crate::features::research_profile()
        } else {
            crate::features::legacy_profile("research").unwrap()
        };
        let route = json!({"provider":"openrouter","model":"openai/gpt-5-chat"});
        std::fs::write(&paths.config, json!({"workspaceRoot":dir.path(),"agents":AgentProfilesConfig::from_profile(profile),
            "llm":{"providers":{"openrouter":{"apiKey":"test-only","baseUrl":"http://127.0.0.1:1"}},"routing":{"chat":route,"general":route,"memory_dream":route,"memory_lawyer":route}}}).to_string()).unwrap();
        let runtime = Arc::new(
            Runtime::start::<crate::composition::DefaultBundle>(&paths)
                .await
                .unwrap(),
        );
        (dir, runtime)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn authenticated_work_api_keeps_idempotency_revision_and_capability_boundaries() {
        let (dir, runtime) = setup(true).await;
        let server = crate::daemon::testing::TestServer::start(runtime.clone()).await;
        let request = WorkCreateRequest {
            related_artifacts: vec![],
            operation_id: OperationId::new(),
            related_work: None,
            spec: ResearchSpec {
                personal_goal: None,
                harness: Default::default(),
                coding: None,
                constraints: vec![],
                goal: "Read the isolated fixture".into(),
                requirements: vec!["A report".into()],
                directories: vec![dir.path().canonicalize().unwrap()],
                web_origins: vec![],
                completion: CompletionPolicy::HumanReview,
                budget: WorkBudget {
                    max_model_calls: Some(2),
                    ..Default::default()
                },
            },
        };
        let first = server.client.work_create(&request).await.unwrap();
        let repeated = server.client.work_create(&request).await.unwrap();
        assert_eq!(first.work_id, repeated.work_id);
        assert_eq!(first.revision, repeated.revision);
        let stale = WorkCommandRequest {
            operation_id: OperationId::new(),
            expected_revision: u64::MAX,
            text: "Pause".into(),
            action: WorkUserAction::Pause,
        };
        let error = server
            .client
            .work_command(first.work_id, &stale)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("revision conflict"));
        let view: WorkQueryResult = server
            .client
            .get_json(&format!("/v1/work-items/{}", first.work_id), &[])
            .await
            .unwrap();
        assert!(matches!(view, WorkQueryResult::Work(_)));
        let artifacts: Page<ContentRecord> = server
            .client
            .get_json(&format!("/v1/work-items/{}/artifacts", first.work_id), &[])
            .await
            .unwrap();
        assert!(artifacts.items.is_empty());
        let changes: WorkQueryResult = server
            .client
            .get_json(
                "/v1/work-items/changes",
                &[("after", "0".into()), ("limit", "1".into())],
            )
            .await
            .unwrap();
        assert!(matches!(changes,WorkQueryResult::Events(ref p) if p.items.len()==1));
        let mut forged = serde_json::to_value(&request).unwrap();
        forged["actor"] = "system".into();
        assert!(serde_json::from_value::<WorkCreateRequest>(forged).is_err());
        drop(server);
        runtime.shutdown(Duration::from_secs(5)).await.unwrap();
        drop(runtime);
        drop(dir);
        let (_dir, disabled) = setup(false).await;
        let server = crate::daemon::testing::TestServer::start(disabled.clone()).await;
        let error = server
            .client
            .get_json::<serde_json::Value>("/v1/work-items", &[])
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("feature_unavailable"));
        drop(server);
        disabled.shutdown(Duration::from_secs(5)).await.unwrap();
    }
}

#[cfg(all(test, feature = "feature-work"))]
#[path = "work_tests.rs"]
mod a5_tests;

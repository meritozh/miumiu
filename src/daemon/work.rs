//! Authenticated HTTP adapter; the WorkRuntime owns durable admission.
use super::server::ApiError;
use crate::work::{ContentRecord, WorkError};
use axum::http::StatusCode;
#[cfg(not(feature = "feature-work"))]
use axum::{
    routing::{get, post},
    Router,
};
use mmdb::context::{PayloadPage, RecordPin};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::sync::Arc;

#[cfg(feature = "feature-work")]
pub(super) use enabled::routes;

#[derive(Debug, Serialize, Deserialize)]
pub struct ArtifactResponse {
    pub record: ContentRecord,
    pub page: PayloadPage,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContentRequest {
    pub pin: RecordPin,
    pub offset: u64,
    pub limit: usize,
}

fn work_api_error(error: WorkError) -> ApiError {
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
    let mut body = json!({ "error": error.to_string(), "code": code });
    if let WorkError::RevisionConflict { expected, actual } = error {
        body["expected_revision"] = expected.into();
        body["current_revision"] = actual.into();
    }
    ApiError(status, body)
}

#[cfg(not(feature = "feature-work"))]
pub(super) fn routes() -> Router<Arc<crate::runtime::chat_runtime::Runtime>> {
    async fn unavailable() -> ApiError {
        work_api_error(WorkError::FeatureUnavailable)
    }
    Router::new()
        .route("/v1/work-items", get(unavailable).post(unavailable))
        .route("/v1/sessions/{session}/goals", get(unavailable))
        .route("/v1/work-items/changes", get(unavailable))
        .route("/v1/attention", get(unavailable))
        .route("/v1/work-items/{id}", get(unavailable))
        .route("/v1/work-items/{id}/commands", post(unavailable))
        .route("/v1/work-items/{id}/events", get(unavailable))
        .route("/v1/work-items/{id}/inputs", get(unavailable))
        .route("/v1/work-items/{id}/attention", get(unavailable))
        .route("/v1/work-items/{id}/deliveries", get(unavailable))
        .route("/v1/work-items/{id}/cycles", get(unavailable))
        .route("/v1/work-items/{id}/artifacts", get(unavailable))
        .route("/v1/work-items/{id}/artifacts/{artifact}", get(unavailable))
        .route("/v1/work-items/{id}/content", post(unavailable))
}

#[cfg(feature = "feature-work")]
mod enabled {
    use super::*;
    use crate::daemon::protocol::validate_request_id;
    use crate::{runtime::chat_runtime::Runtime, work::*};
    use axum::{
        extract::{rejection::JsonRejection, DefaultBodyLimit, Path, Query, State},
        http::HeaderMap,
        response::IntoResponse,
        routing::{get, post},
        Json, Router,
    };
    use miumiu_core::WorkId;

    #[derive(Default, Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct WorkListQuery {
        pub phase: Option<WorkPhase>,
        pub after: Option<String>,
        #[serde(default)]
        pub limit: usize,
    }

    #[derive(Default, Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct CursorQuery {
        pub after: Option<String>,
        #[serde(default)]
        pub limit: usize,
    }

    #[derive(Default, Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct SequenceQuery {
        #[serde(default)]
        pub after: u64,
        #[serde(default)]
        pub limit: usize,
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct ArtifactQuery {
        pub version: u64,
        #[serde(default)]
        pub offset: u64,
        #[serde(default = "body_page")]
        pub limit: usize,
    }
    fn body_page() -> usize {
        64 * 1024
    }

    pub(in super::super) fn routes() -> Router<Arc<Runtime>> {
        Router::new()
            .route("/v1/work-items", get(list).post(create))
            .route("/v1/sessions/{session}/goals", get(goals))
            .route("/v1/work-items/changes", get(changes))
            .route("/v1/attention", get(pending_attention))
            .route("/v1/work-items/{id}", get(show))
            .route("/v1/work-items/{id}/commands", post(command))
            .route("/v1/work-items/{id}/events", get(events))
            .route("/v1/work-items/{id}/inputs", get(inputs))
            .route("/v1/work-items/{id}/attention", get(attention))
            .route("/v1/work-items/{id}/deliveries", get(deliveries))
            .route("/v1/work-items/{id}/cycles", get(cycles))
            .route("/v1/work-items/{id}/artifacts", get(artifacts))
            .route("/v1/work-items/{id}/artifacts/{artifact}", get(artifact))
            .route("/v1/work-items/{id}/content", post(content))
            .layer(DefaultBodyLimit::max(MAX_COMMAND_BYTES))
    }

async fn execute<T: Serialize + Send + 'static>(
    runtime: Arc<Runtime>,
    call: impl FnOnce(&WorkRuntime) -> WorkResult<T> + Send + 'static,
) -> Result<impl IntoResponse, ApiError> {
    let work = runtime.work().map_err(work_api_error)?.clone();
    let owner = work.clone();
    // A blocking lease survives request cancellation and is drained by shutdown.
    let value = work
        .blocking(move || call(&owner).map_err(Into::into))
        .await
        .map_err(|error| match error.downcast::<WorkError>() {
            Ok(error) => work_api_error(error),
            Err(error) => {
                tracing::error!(%error, "work request failed");
                work_api_error(WorkError::Corrupt("work request failed".into()))
            }
        })?;
    Ok(Json(value))
}

fn parse_command<T>(headers: &HeaderMap, body: Result<Json<T>, JsonRejection>) -> Result<T, ApiError> {
    let id = headers
        .get(crate::daemon::protocol::DAEMON_REQUEST_ID_HEADER)
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| work_api_error(WorkError::Invalid("missing x-miumiu-request-id")))?;
    validate_request_id(id)
        .map_err(|_| work_api_error(WorkError::Invalid("invalid x-miumiu-request-id")))?;
    body.map(|Json(v)| v)
        .map_err(|e| ApiError(e.status(), json!({ "error": e.body_text(), "code": "invalid_body" })))
}

async fn create(
    State(runtime): State<Arc<Runtime>>,
    headers: HeaderMap,
    body: Result<Json<WorkCreateRequest>, JsonRejection>,
) -> Result<impl IntoResponse, ApiError> {
    let body = parse_command(&headers, body)?;
    let features = runtime.feature_snapshot().clone();
    execute(runtime, move |work| work.create(features, body)).await
}

async fn command(
    State(runtime): State<Arc<Runtime>>,
    Path(id): Path<WorkId>,
    headers: HeaderMap,
    body: Result<Json<WorkCommandRequest>, JsonRejection>,
) -> Result<impl IntoResponse, ApiError> {
    let body = parse_command(&headers, body)?;
    let features = runtime.feature_snapshot().clone();
    execute(runtime, move |work| work.command(features, id, body)).await
}

async fn show(
    State(runtime): State<Arc<Runtime>>,
    Path(id): Path<WorkId>,
) -> Result<impl IntoResponse, ApiError> {
    execute(runtime, move |work| work.query(WorkQuery::Get(id))).await
}

async fn goals(
    State(runtime): State<Arc<Runtime>>,
    Path(session): Path<String>,
    Query(q): Query<CursorQuery>,
) -> Result<impl IntoResponse, ApiError> {
    execute(runtime, move |w| {
        w.session_goals(&session, q.after.as_deref(), if q.limit == 0 { 16 } else { q.limit })
    })
    .await
}

async fn list(
    State(runtime): State<Arc<Runtime>>,
    Query(q): Query<WorkListQuery>,
) -> Result<impl IntoResponse, ApiError> {
    execute(runtime, move |work| {
        work.query(WorkQuery::List {
            phase: q.phase,
            after: q.after,
            limit: q.limit,
        })
    })
    .await
}

async fn artifacts(
    State(runtime): State<Arc<Runtime>>,
    Path(id): Path<WorkId>,
    Query(q): Query<CursorQuery>,
) -> Result<impl IntoResponse, ApiError> {
    execute(runtime, move |work| work.artifacts(id, q.after.as_deref(), q.limit)).await
}

async fn pending_attention(
    State(runtime): State<Arc<Runtime>>,
    Query(q): Query<CursorQuery>,
) -> Result<impl IntoResponse, ApiError> {
    execute(runtime, move |work| {
        work.query(WorkQuery::PendingAttention {
            after: q.after,
            limit: q.limit,
        })
    })
    .await
}

async fn changes(
    State(runtime): State<Arc<Runtime>>,
    Query(q): Query<SequenceQuery>,
) -> Result<impl IntoResponse, ApiError> {
    execute(runtime, move |work| {
        work.query(WorkQuery::Changes {
            after: q.after,
            limit: q.limit,
        })
    })
    .await
}

macro_rules! sequence_endpoint {
    ($name:ident, $variant:ident) => {
        async fn $name(
            State(runtime): State<Arc<Runtime>>,
            Path(id): Path<WorkId>,
            Query(q): Query<SequenceQuery>,
        ) -> Result<impl IntoResponse, ApiError> {
            execute(runtime, move |work| {
                work.query(WorkQuery::$variant {
                    work_id: id,
                    after: q.after,
                    limit: q.limit,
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
    Query(q): Query<ArtifactQuery>,
) -> Result<impl IntoResponse, ApiError> {
    execute(runtime, move |work| {
        let record = work.artifact(id, &artifact, q.version)?;
        let page = work.read(id, &record.pin, q.offset, q.limit)?;
        Ok(ArtifactResponse { record, page })
    })
    .await
}

async fn content(
    State(runtime): State<Arc<Runtime>>,
    Path(id): Path<WorkId>,
    Json(body): Json<ContentRequest>,
) -> Result<impl IntoResponse, ApiError> {
    execute(runtime, move |work| work.read(id, &body.pin, body.offset, body.limit)).await
}
}

#[cfg(all(test, feature = "feature-work"))]
mod tests {
    use super::*;
    use crate::{
        memory::paths::RuntimePaths,
        runtime::{chat_runtime::Runtime, config::AgentProfilesConfig},
        work::*,
    };
    use mmdb::native_memory::OperationId;
    use std::time::Duration;

    async fn setup(enabled: bool) -> (tempfile::TempDir, Arc<Runtime>) {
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
        assert!(server
            .client
            .work_command(first.work_id, &stale)
            .await
            .unwrap_err()
            .to_string()
            .contains("revision conflict"));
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
        assert!(matches!(changes, WorkQueryResult::Events(ref p) if p.items.len() == 1));
        let mut forged = serde_json::to_value(&request).unwrap();
        forged["actor"] = "system".into();
        assert!(serde_json::from_value::<WorkCreateRequest>(forged).is_err());
        drop(server);
        runtime.shutdown(Duration::from_secs(5)).await.unwrap();
        drop(runtime);
        drop(dir);

        let (_dir, disabled) = setup(false).await;
        let server = crate::daemon::testing::TestServer::start(disabled.clone()).await;
        assert!(server
            .client
            .get_json::<serde_json::Value>("/v1/work-items", &[])
            .await
            .unwrap_err()
            .to_string()
            .contains("feature_unavailable"));
        drop(server);
        disabled.shutdown(Duration::from_secs(5)).await.unwrap();
    }
}

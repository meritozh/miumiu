//! Authenticated transport for the per-root layout.
use super::server::ApiError;
use crate::runtime::{
    chat_runtime::Runtime,
    desktop_layout::{DesktopLayoutStore, LayoutError},
};
use axum::{
    extract::{rejection::JsonRejection, Query, State},
    http::StatusCode,
    routing::get,
    Json, Router,
};
use miumiu_contracts::desktop_layout::{DesktopLayout, DesktopLayoutRevision, PutDesktopLayout};
use serde::Deserialize;
use serde_json::json;
use std::sync::Arc;

pub(super) fn routes() -> Router<Arc<Runtime>> {
    Router::new().route("/v1/desktop/layout", get(read).put(put).delete(delete))
}

async fn access<T: Send + 'static>(
    runtime: Arc<Runtime>,
    operation: impl FnOnce(&DesktopLayoutStore) -> Result<T, LayoutError> + Send + 'static,
) -> Result<T, ApiError> {
    tokio::task::spawn_blocking(move || operation(&runtime.desktop_layout))
        .await
        .map_err(|e| ApiError::context("desktopLayout", &e.into()))?
        .map_err(|error| match error {
            LayoutError::Missing => {
                ApiError(StatusCode::NOT_FOUND, json!({"error": error.to_string()}))
            }
            LayoutError::Conflict(revision) => ApiError(
                StatusCode::CONFLICT,
                json!(DesktopLayoutRevision { revision }),
            ),
            LayoutError::TooDeep => ApiError::bad_request(error.to_string()),
            LayoutError::TooLarge => ApiError(
                StatusCode::PAYLOAD_TOO_LARGE,
                json!({"error": error.to_string()}),
            ),
            other => ApiError::context("desktopLayout", &other.into()),
        })
}

async fn read(State(runtime): State<Arc<Runtime>>) -> Result<Json<DesktopLayout>, ApiError> {
    access(runtime, DesktopLayoutStore::get).await.map(Json)
}

async fn put(
    State(runtime): State<Arc<Runtime>>,
    body: Result<Json<PutDesktopLayout>, JsonRejection>,
) -> Result<Json<DesktopLayoutRevision>, ApiError> {
    let Json(request) = body.map_err(|error| {
        if error.status() == StatusCode::PAYLOAD_TOO_LARGE {
            ApiError(error.status(), json!({"error": "request body too large"}))
        } else {
            ApiError::bad_request("invalid desktop layout request")
        }
    })?;
    let revision = access(runtime, move |store| store.put(request)).await?;
    Ok(Json(DesktopLayoutRevision { revision }))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DeleteLayout {
    expected_revision: u64,
}

async fn delete(
    State(runtime): State<Arc<Runtime>>,
    Query(query): Query<DeleteLayout>,
) -> Result<Json<DesktopLayoutRevision>, ApiError> {
    let revision = access(runtime, move |store| store.delete(query.expected_revision)).await?;
    Ok(Json(DesktopLayoutRevision { revision }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::{
        protocol::{
            DaemonEventPayload, DAEMON_API_VERSION, DAEMON_API_VERSION_HEADER,
            MEMORY_OPERATOR_CAPABILITY_HEADER,
        },
        server::ChatServer,
        testing::standard_runtime,
    };
    use reqwest::{Method, RequestBuilder};
    use serde_json::Value;

    async fn response(request: RequestBuilder, status: StatusCode) -> Value {
        let response = request.send().await.unwrap();
        assert_eq!(response.status(), status);
        response.json().await.unwrap()
    }

    #[tokio::test]
    async fn authenticated_layout_cas_and_change_feed() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = standard_runtime(&dir).await;
        let mut events = runtime.control_events().subscribe();
        let (shutdown, receiver) = tokio::sync::watch::channel(false);
        let capability = uuid::Uuid::new_v4().to_string();
        let server = ChatServer::start(runtime.clone(), 0, None, capability.clone(), receiver)
            .await
            .unwrap();
        let url = format!("http://127.0.0.1:{}/v1/desktop/layout", server.port);
        let client = reqwest::Client::new();
        let request = |method| {
            client
                .request(method, &url)
                .header(MEMORY_OPERATOR_CAPABILITY_HEADER, &capability)
                .header(DAEMON_API_VERSION_HEADER, DAEMON_API_VERSION)
        };
        let put = |expected: u64, value: Value| {
            request(Method::PUT).json(&json!({
                "format": "miumiu.desktop.layout.v1", "expectedRevision": expected, "value": value,
            }))
        };
        let delete =
            |expected: u64| request(Method::DELETE).query(&[("expectedRevision", expected)]);
        for method in [Method::GET, Method::PUT, Method::DELETE] {
            assert_eq!(
                client.request(method, &url).send().await.unwrap().status(),
                StatusCode::UNAUTHORIZED
            );
        }
        response(request(Method::GET), StatusCode::NOT_FOUND).await;
        response(delete(0), StatusCode::NOT_FOUND).await;
        for invalid in [
            json!({}),
            json!({"format":"Bad", "expectedRevision":0, "value":null}),
        ] {
            response(request(Method::PUT).json(&invalid), StatusCode::BAD_REQUEST).await;
        }
        response(
            put(0, json!("x".repeat(256 * 1024))),
            StatusCode::PAYLOAD_TOO_LARGE,
        )
        .await;
        let nested = |depth| (0..depth).fold(Value::Null, |child, _| Value::Array(vec![child]));
        response(put(0, nested(126)), StatusCode::BAD_REQUEST).await;
        response(put(0, json!({"dock":nested(64)})), StatusCode::BAD_REQUEST).await;
        assert!(events.is_empty());
        response(request(Method::GET), StatusCode::NOT_FOUND).await;

        let value = json!({"dock":{"center":{"panels":["chat"]}}});
        assert_eq!(
            response(put(0, value.clone()), StatusCode::OK).await,
            json!({"revision":1})
        );
        assert_eq!(
            response(request(Method::GET), StatusCode::OK).await,
            json!({"format":"miumiu.desktop.layout.v1", "revision":1, "value":value})
        );
        assert_eq!(
            response(put(1, nested(64)), StatusCode::OK).await,
            json!({"revision":2})
        );
        assert_eq!(
            response(put(1, json!(null)), StatusCode::CONFLICT).await,
            json!({"revision":2})
        );
        assert_eq!(
            response(delete(1), StatusCode::CONFLICT).await,
            json!({"revision":2})
        );
        assert_eq!(
            response(delete(2), StatusCode::OK).await,
            json!({"revision":3})
        );
        response(request(Method::GET), StatusCode::NOT_FOUND).await;
        response(delete(2), StatusCode::NOT_FOUND).await;
        assert_eq!(
            response(put(2, json!(null)), StatusCode::CONFLICT).await,
            json!({"revision":0})
        );
        assert_eq!(
            response(put(0, value), StatusCode::OK).await,
            json!({"revision":4})
        );
        for expected in 1..=4 {
            let event = events.try_recv().unwrap();
            assert!(
                matches!(event, DaemonEventPayload::DesktopLayoutChanged { revision } if revision == expected)
            );
            assert_eq!(
                json!(event),
                json!({"event":"desktop_layout_changed","value":{"revision":expected}})
            );
        }
        assert!(events.is_empty());
        shutdown.send(true).unwrap();
        server.abort_for_test();
        runtime
            .shutdown(std::time::Duration::from_secs(5))
            .await
            .unwrap();
    }
}

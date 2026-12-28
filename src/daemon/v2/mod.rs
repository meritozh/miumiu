//! API 4. Router construction is separate from the listener and lifecycle.
//! Only the setup router is valid before acquiring the kernel lease.
mod control;
mod input;
mod memory;
mod projects;
mod sessions;
mod streams;
mod view;

use super::{
    auth::{auth_middleware, load_or_create_capability, AuthState},
    error::{sanitize_error, ApiError},
    setup,
};
use axum::{
    extract::DefaultBodyLimit,
    middleware,
    routing::{get, post},
    Json, Router,
};
use miumiu_client as wire;
use plugin_config::RuntimePaths;
use tokio_util::sync::CancellationToken;

use crate::{composition::Composition, kernel};
use axum::http::StatusCode;
use miumiu_core::decide::Rejection;
use std::sync::Arc;

// Axum can signal graceful completion just before dropping the connection's
// router. Drop each composition reference before releasing its tracker token.
#[derive(Clone)]
struct App {
    composition: Arc<Composition>,
    _handler: tokio_util::task::task_tracker::TaskTrackerToken,
}

impl std::ops::Deref for App {
    type Target = Composition;

    fn deref(&self) -> &Composition {
        &self.composition
    }
}

type Reply<T> = Result<Json<T>, ApiError>;

impl From<kernel::Error> for ApiError {
    fn from(error: kernel::Error) -> Self {
        use kernel::Error as K;
        let status = match &error {
            K::NotFound => StatusCode::NOT_FOUND,
            K::Rejected(Rejection::Denied) => StatusCode::FORBIDDEN,
            K::Rejected(Rejection::Gone) => StatusCode::GONE,
            K::Rejected(
                Rejection::Stale
                | Rejection::StaleGate
                | Rejection::Conflict
                | Rejection::Busy
                | Rejection::NotPending
                | Rejection::NotRunning,
            ) => StatusCode::CONFLICT,
            K::Rejected(_) | K::Head(_) | K::Mode(_) => StatusCode::BAD_REQUEST,
            K::MemoryConflict { current } | K::SettingConflict { current } => {
                return ApiError(
                    StatusCode::CONFLICT,
                    serde_json::json!({"error":error.to_string(),"revision":current}),
                )
            }
            K::Stopped | K::RecoveryBlocked(_) => StatusCode::SERVICE_UNAVAILABLE,
            K::Host(_) | K::Store(_) | K::Worker(_) => {
                return ApiError::internal("kernel", &error.into())
            }
        };
        ApiError::status(status, sanitize_error(&error))
    }
}

fn encoding(error: serde_json::Error) -> ApiError {
    ApiError::internal("setting", &error.into())
}

/// The authenticated router for a running kernel.
pub fn router(app: Arc<Composition>) -> anyhow::Result<Router> {
    let app = App {
        _handler: app.task_token(),
        composition: app,
    };
    let routes = Router::new()
        .merge(control::routes())
        .merge(memory::routes())
        .merge(projects::routes())
        .layer(DefaultBodyLimit::max(1024 * 1024))
        .merge(sessions::routes())
        .merge(streams::routes())
        .with_state(app.clone());
    protect(app.paths(), routes, "ok", app.cancellation())
}

fn invalid(error: impl std::fmt::Display) -> ApiError {
    ApiError::bad_request(sanitize_error(&error))
}

fn protect(
    paths: &RuntimePaths,
    routes: Router,
    status: &'static str,
    stop: CancellationToken,
) -> anyhow::Result<Router> {
    let auth = AuthState {
        general_token: plugin_config::load_daemon_config(paths)?.effective_auth_token(),
        memory_operator_capability: load_or_create_capability(&paths.memory_operator_capability())?,
        data_root: paths.root.clone(),
    };
    Ok(routes
        .route(
            "/health",
            get(move || {
                let (code, status) = if stop.is_cancelled() {
                    (StatusCode::SERVICE_UNAVAILABLE, "stopped")
                } else {
                    (StatusCode::OK, status)
                };
                async move {
                    (code, Json(wire::Health {
                        status: status.into(),
                        version: env!("CARGO_PKG_VERSION").into(),
                        api_version: wire::API_VERSION,
                        pid: std::process::id(),
                    }))
                }
            }),
        )
        .layer(middleware::from_fn_with_state(auth, auth_middleware))
        .layer(middleware::map_response(
            |mut response: axum::response::Response| async move {
                response
                    .headers_mut()
                    .insert(wire::API_VERSION_HEADER, wire::API_VERSION.into());
                response
            },
        )))
}

/// The caller drains this listener on configured.cancelled() and retains
/// the socket for the full router. Failed writes leave onboarding active.
pub fn setup_router(paths: &RuntimePaths, configured: CancellationToken) -> anyhow::Result<Router> {
    let status = paths.clone();
    let save = paths.clone();
    let skip = paths.clone();
    let saved = configured.clone();
    let skipped = configured.clone();
    let routes = Router::new()
        .route(
            "/v2/setup/status",
            get(move || async move { Json(setup::build_control_status(&status, true)) }),
        )
        .route(
            "/v2/setup",
            post(move |Json(request): Json<wire::SetupRequest>| async move {
                setup::persist_valid_choices(&save, &request).map_err(invalid)?;
                Ok::<_, ApiError>(complete(saved))
            }),
        )
        .route(
            "/v2/setup/skip",
            post(move || async move {
                setup::persist_skip_setup(&skip).map_err(invalid)?;
                Ok::<_, ApiError>(complete(skipped))
            }),
        )
        .layer(DefaultBodyLimit::max(1024 * 1024));
    protect(paths, routes, "setup", configured)
}

fn complete(configured: CancellationToken) -> Json<wire::SetupResponse> {
    configured.cancel();
    Json(wire::SetupResponse {
        saved: true,
        restart_required: false,
    })
}

#[cfg(test)]
mod tests;

//! API 3. Router construction is separate from the listener and lifecycle.
//! Only the setup router is valid before acquiring the kernel lease.
use super::{
    auth::{auth_middleware, AuthState},
    error::{sanitize_error, ApiError},
    protocol::load_or_create_capability,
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

fn invalid(error: impl std::fmt::Display) -> ApiError {
    ApiError::bad_request(sanitize_error(&error))
}

fn protect(paths: &RuntimePaths, routes: Router, status: &'static str) -> anyhow::Result<Router> {
    let auth = AuthState {
        version: wire::API_VERSION,
        general_token: plugin_config::load_daemon_config(paths)?.effective_auth_token(),
        memory_operator_capability: load_or_create_capability(&paths.memory_operator_capability())?,
        data_root: paths.root.clone(),
    };
    Ok(routes
        .route(
            "/health",
            get(move || async move {
                Json(wire::Health {
                    status: status.into(),
                    version: env!("CARGO_PKG_VERSION").into(),
                    api_version: wire::API_VERSION,
                    pid: std::process::id(),
                })
            }),
        )
        .layer(middleware::from_fn_with_state(auth, auth_middleware)))
}

fn control_status(paths: &RuntimePaths, needs_setup: bool) -> Json<wire::ControlStatus> {
    Json(wire::ControlStatus {
        api_version: wire::API_VERSION,
        ..setup::build_control_status(paths, needs_setup)
    })
}

/// The caller drains this listener on configured.cancelled() and retains
/// the socket for the full router. Failed writes leave onboarding active.
pub fn setup_router(paths: &RuntimePaths, configured: CancellationToken) -> anyhow::Result<Router> {
    let status = paths.clone();
    let save = paths.clone();
    let skip = paths.clone();
    let saved = configured.clone();
    let routes = Router::new()
        .route(
            "/v2/setup/status",
            get(move || async move { control_status(&status, true) }),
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
                Ok::<_, ApiError>(complete(configured))
            }),
        )
        .layer(DefaultBodyLimit::max(1024 * 1024));
    protect(paths, routes, "setup")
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

use super::{wire, App, Reply};
use crate::llm::types::RouteConfig;
use crate::rpc::control;
use axum::{
    extract::{Query, State},
    routing::{get, post},
    Json, Router,
};
use serde::Deserialize;
pub(super) fn routes() -> Router<App> {
    Router::new()
        .route("/v2/bootstrap", get(bootstrap))
        .route("/v2/setup/status", get(status))
        .route("/v2/setup", post(save_setup))
        .route("/v2/setup/skip", post(skip))
        .route("/v2/settings", get(read).post(update))
        .route("/v2/settings/chat-route", post(route))
        .route("/v2/settings/catalog", get(catalog))
        .route("/v2/settings/catalog/refresh", post(refresh_catalog))
        .route("/v2/settings/catalog/diff", get(diff))
        .route("/v2/settings/catalog/reset", post(reset))
        .route("/v2/harness/profiles", get(profiles).post(save_profile))
        .route("/v2/harness/candidates", get(candidates))
}
#[derive(Deserialize)]
struct CatalogQuery {
    provider: Option<String>,
}

async fn bootstrap(State(app): State<App>) -> Reply<wire::Bootstrap> {
    Ok(Json(control::bootstrap(&app).await?))
}

async fn status(State(app): State<App>) -> Json<wire::ControlStatus> {
    Json(control::status(&app).await)
}

async fn save_setup(
    State(app): State<App>,
    Json(body): Json<wire::SetupRequest>,
) -> Reply<wire::SetupResponse> {
    Ok(Json(control::save_setup(&app, body).await?))
}

async fn skip(State(app): State<App>) -> Reply<wire::SetupResponse> {
    Ok(Json(control::skip(&app).await?))
}

async fn read(State(app): State<App>) -> Json<wire::SettingsSnapshot> {
    Json(control::read(&app).await)
}

async fn update(
    State(app): State<App>,
    Json(body): Json<wire::UpdateSettingsRequest>,
) -> Reply<wire::UpdateSettingsResponse> {
    Ok(Json(control::update(&app, body).await?))
}

async fn route(
    State(app): State<App>,
    Json(body): Json<wire::ModelRouteRequest>,
) -> Reply<RouteConfig> {
    Ok(Json(control::route(&app, body).await?))
}

async fn catalog(
    State(app): State<App>,
    Query(q): Query<CatalogQuery>,
) -> Reply<Vec<wire::ModelSummary>> {
    Ok(Json(control::catalog(&app, q.provider).await?))
}

async fn refresh_catalog(State(app): State<App>) -> Reply<wire::CatalogDiff> {
    Ok(Json(control::refresh_catalog(&app).await?))
}

async fn diff(State(app): State<App>) -> Reply<wire::CatalogDiff> {
    Ok(Json(control::diff(&app).await?))
}

async fn reset(State(app): State<App>) -> Reply<()> {
    Ok(Json(control::reset(&app).await?))
}

async fn profiles(State(app): State<App>) -> Reply<Vec<wire::Profile>> {
    Ok(Json(control::profiles(&app).await?))
}

async fn save_profile(
    State(app): State<App>,
    Json(profile): Json<wire::Profile>,
) -> Reply<wire::SetupResponse> {
    Ok(Json(control::save_profile(&app, profile).await?))
}

async fn candidates(State(app): State<App>) -> Json<Vec<wire::Candidate>> {
    Json(control::candidates(&app).await)
}

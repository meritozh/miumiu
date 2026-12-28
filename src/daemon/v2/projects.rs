use super::{wire, App, Reply};
use crate::rpc::projects;
use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    routing::{get, patch},
    Json, Router,
};
pub(super) fn routes() -> Router<App> {
    Router::new()
        .route("/v2/projects", get(list).post(create))
        .route("/v2/projects/{id}", patch(update).delete(delete))
        .route(
            "/v2/ui/layout",
            get(layout).put(put_layout).delete(delete_layout),
        )
        .route("/v2/workspace/files", get(files))
}

async fn list(State(app): State<App>) -> Reply<Vec<wire::Project>> {
    Ok(Json(projects::all(&app).await?))
}

async fn create(
    State(app): State<App>,
    Json(request): Json<wire::CreateProjectRequest>,
) -> Reply<wire::Project> {
    Ok(Json(projects::create(&app, request).await?))
}

async fn update(
    State(app): State<App>,
    Path(id): Path<String>,
    Json(request): Json<wire::PatchProject>,
) -> Reply<wire::Project> {
    Ok(Json(projects::update(&app, id, request).await?))
}

async fn delete(
    State(app): State<App>,
    Path(id): Path<String>,
    Query(expected): Query<wire::Expected>,
) -> Reply<wire::Revision> {
    Ok(Json(projects::delete(&app, id, expected).await?))
}

async fn layout(State(app): State<App>) -> Reply<wire::DesktopLayout> {
    Ok(Json(projects::layout(&app).await?))
}

async fn put_layout(
    State(app): State<App>,
    Json(body): Json<wire::PutDesktopLayout>,
) -> Reply<wire::Revision> {
    if serde_json::to_vec(&body.value)
        .map_err(super::invalid)?
        .len()
        > projects::MAX_LAYOUT_BYTES
    {
        return Err(super::ApiError(
            StatusCode::PAYLOAD_TOO_LARGE,
            serde_json::json!({"ok":false,"error":projects::LAYOUT_TOO_LARGE}),
        ));
    }
    Ok(Json(projects::put_layout(&app, body).await?))
}

async fn delete_layout(
    State(app): State<App>,
    Query(expected): Query<wire::Expected>,
) -> Reply<wire::Revision> {
    Ok(Json(projects::delete_layout(&app, expected).await?))
}

async fn files(
    State(app): State<App>,
    Query(query): Query<wire::WorkspaceFilesQuery>,
) -> Reply<wire::WorkspaceFiles> {
    Ok(Json(projects::files(&app, query).await?))
}

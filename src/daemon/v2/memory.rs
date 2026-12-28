use super::{wire, App, Reply};
use crate::rpc::memory;
use axum::{
    extract::{Path, Query, State},
    routing::{get, post},
    Json, Router,
};
use uuid::Uuid;
pub(super) fn routes() -> Router<App> {
    Router::new()
        .route("/v2/memory", get(list).post(remember))
        .route("/v2/memory/clear", post(clear))
        .route("/v2/memory/{id}/confirm", post(confirm))
        .route("/v2/memory/{id}", get(detail).patch(revise).delete(forget))
}

async fn list(
    State(app): State<App>,
    Query(query): Query<wire::MemoryQuery>,
) -> Reply<wire::MemoryPage> {
    Ok(Json(memory::list(&app, query).await?))
}

async fn detail(State(app): State<App>, Path(id): Path<Uuid>) -> Reply<wire::MemoryDetail> {
    Ok(Json(memory::detail(&app, id).await?))
}

async fn remember(State(app): State<App>, Json(body): Json<wire::Remember>) -> Reply<wire::Memory> {
    Ok(Json(memory::remember(&app, body).await?))
}

async fn confirm(
    State(app): State<App>,
    Path(id): Path<Uuid>,
    Json(body): Json<wire::ConfirmMemory>,
) -> Reply<wire::Memory> {
    Ok(Json(memory::confirm(&app, id, body).await?))
}

async fn revise(
    State(app): State<App>,
    Path(id): Path<Uuid>,
    Json(body): Json<wire::Revise>,
) -> Reply<wire::Memory> {
    Ok(Json(memory::revise(&app, id, body).await?))
}

async fn forget(
    State(app): State<App>,
    Path(id): Path<Uuid>,
    Query(body): Query<wire::Forget>,
) -> Reply<wire::Memory> {
    Ok(Json(memory::forget(&app, id, body).await?))
}

async fn clear(State(app): State<App>) -> Reply<usize> {
    Ok(Json(memory::clear(&app).await?))
}

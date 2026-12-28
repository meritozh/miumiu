use super::ApiError;
use super::{wire, App, Reply};
use crate::rpc::sessions;
use axum::{
    extract::{DefaultBodyLimit, Path, Query, State},
    routing::{get, post},
    Json, Router,
};
use uuid::Uuid;
pub(super) fn routes() -> Router<App> {
    Router::new()
        .route("/v2/sessions", get(list).post(open))
        .route("/v2/sessions/{id}", get(read).patch(title))
        .route("/v2/sessions/{id}/history", get(history))
        .route("/v2/sessions/{id}/blobs/{key}", get(blob))
        .route("/v2/sessions/{id}/withdraw", post(withdraw))
        .route("/v2/sessions/{id}/stop", post(stop))
        .route("/v2/sessions/{id}/mode", post(change_mode))
        .route("/v2/sessions/{id}/purge", get(preview).post(purge))
        .route("/v2/gates/{id}", post(gate))
        .layer(DefaultBodyLimit::max(1024 * 1024))
        .route(
            "/v2/sessions/{id}/input",
            post(submit).layer(DefaultBodyLimit::max(
                wire::MAX_MEDIA_BYTES * 4 / 3 + 128 * 1024,
            )),
        )
}
fn decode(input: wire::Input) -> Result<wire::rpc::Input, ApiError> {
    use base64::{engine::general_purpose::STANDARD, Engine};
    use wire::rpc::InputPart;
    let parts = input
        .parts
        .into_iter()
        .map(|part| {
            Ok(match part {
                wire::InputPart::Text { text } => InputPart::Text(text),
                wire::InputPart::File { name, path } => InputPart::File { name, path },
                wire::InputPart::Image { base64 } => {
                    InputPart::Image(STANDARD.decode(base64).map_err(super::invalid)?)
                }
            })
        })
        .collect::<Result<_, ApiError>>()?;
    Ok(wire::rpc::Input {
        receipt_id: input.receipt_id,
        parts,
        reply_to: input.reply_to,
        when_busy: input.when_busy,
        self_contained: input.self_contained,
    })
}

async fn list(State(app): State<App>) -> Reply<Vec<wire::Session>> {
    Ok(Json(sessions::all(&app).await?))
}

async fn read(State(app): State<App>, Path(id): Path<Uuid>) -> Reply<wire::Session> {
    Ok(Json(sessions::read(&app, id).await?))
}

async fn open(State(app): State<App>, Json(request): Json<wire::Open>) -> Reply<Uuid> {
    Ok(Json(sessions::open(&app, request).await?))
}

async fn title(
    State(app): State<App>,
    Path(id): Path<Uuid>,
    Json(body): Json<wire::Title>,
) -> Reply<()> {
    Ok(Json(sessions::title(&app, id, body).await?))
}

async fn history(
    State(app): State<App>,
    Path(id): Path<Uuid>,
    Query(q): Query<wire::HistoryQuery>,
) -> Reply<wire::History> {
    Ok(Json(sessions::history(&app, id, q).await?))
}

async fn blob(
    State(app): State<App>,
    Path((id, key)): Path<(Uuid, String)>,
) -> Result<Vec<u8>, ApiError> {
    Ok(sessions::blob(&app, id, key).await?)
}

async fn submit(
    State(app): State<App>,
    Path(id): Path<Uuid>,
    Json(body): Json<wire::Input>,
) -> Reply<wire::Receipt> {
    let input = tokio::task::spawn_blocking(move || decode(body))
        .await
        .map_err(super::invalid)??;
    Ok(Json(sessions::submit(&app, id, input).await?))
}

async fn withdraw(
    State(app): State<App>,
    Path(id): Path<Uuid>,
    Json(body): Json<wire::Withdraw>,
) -> Reply<()> {
    Ok(Json(sessions::withdraw(&app, id, body).await?))
}

async fn stop(State(app): State<App>, Path(id): Path<Uuid>) -> Reply<()> {
    Ok(Json(sessions::stop(&app, id).await?))
}

async fn change_mode(
    State(app): State<App>,
    Path(id): Path<Uuid>,
    Json(mode): Json<wire::Mode>,
) -> Reply<wire::ModeChange> {
    Ok(Json(sessions::change_mode(&app, id, mode).await?))
}

async fn preview(State(app): State<App>, Path(id): Path<Uuid>) -> Reply<wire::Purge> {
    Ok(Json(sessions::preview(&app, id).await?))
}

async fn purge(
    State(app): State<App>,
    Path(id): Path<Uuid>,
    Json(body): Json<wire::Confirm>,
) -> Reply<wire::Purge> {
    Ok(Json(sessions::purge(&app, id, body).await?))
}

async fn gate(
    State(app): State<App>,
    Path(id): Path<Uuid>,
    Json(action): Json<wire::GateCommand>,
) -> Reply<()> {
    Ok(Json(sessions::gate(&app, id, action).await?))
}

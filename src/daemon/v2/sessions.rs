use super::{input, invalid, projects, view, wire, ApiError, App, Reply};
use crate::{
    composition::{SessionAgent, SessionOptions},
    kernel::{PreviewDigest, PurgeReport},
};
use axum::{
    extract::{DefaultBodyLimit, Path, Query, State},
    routing::{get, post},
    Json, Router,
};
use miumiu_core::{
    decide::ReceiptStatus,
    entry::{Answer, Resolution},
    permission::Asked,
    session::{AgentRef, BlobRef, GateId, ReceiptId, SessionId},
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
            post(submit).layer(DefaultBodyLimit::max(input::BODY_LIMIT)),
        )
}

async fn list(State(app): State<App>) -> Reply<Vec<wire::Session>> {
    Ok(Json(
        app.kernel()
            .sessions()
            .await?
            .into_iter()
            .map(view::session)
            .collect(),
    ))
}

async fn read(State(app): State<App>, Path(id): Path<Uuid>) -> Reply<wire::Session> {
    Ok(Json(view::session(app.kernel().head(SessionId(id)).await?)))
}

fn asked(mode: wire::Mode) -> Asked {
    Asked {
        runtime: mode.runtime,
        interaction: mode.interaction,
    }
}

async fn open(State(app): State<App>, Json(request): Json<wire::Open>) -> Reply<Uuid> {
    if let (Some(fork), None) = (&request.fork, &request.options) {
        return Ok(Json(
            app.kernel().fork(SessionId(fork.session), fork.at).await?.0,
        ));
    }
    let options = request.options.unwrap_or_default();
    let project = match options.project_id {
        Some(id) => Some(projects::project(&app, id).await?.project),
        None => None,
    };
    let agent = match &options.agent {
        wire::Agent::Builtin => SessionAgent::Builtin,
        wire::Agent::Pinned { provider, model } => SessionAgent::Pinned {
            provider: *provider,
            model,
        },
        wire::Agent::External { profile } => SessionAgent::External(profile),
    };
    let open = app
        .prepare_session(SessionOptions {
            agent,
            mode: asked(options.mode),
            project: project.as_ref(),
            workspace: None,
        })
        .await
        .map_err(invalid)?;
    let id = match request.fork {
        Some(fork) => {
            app.kernel()
                .fork_with(SessionId(fork.session), fork.at, open)
                .await?
        }
        None => app.kernel().open(open).await?,
    };
    Ok(Json(id.0))
}

async fn title(
    State(app): State<App>,
    Path(id): Path<Uuid>,
    Json(body): Json<wire::Title>,
) -> Reply<()> {
    Ok(Json(
        app.kernel().set_title(SessionId(id), body.title).await?,
    ))
}

async fn history(
    State(app): State<App>,
    Path(id): Path<Uuid>,
    Query(q): Query<wire::HistoryQuery>,
) -> Reply<wire::History> {
    let page = app
        .kernel()
        .history(SessionId(id), q.before, q.limit.unwrap_or(64))
        .await?;
    Ok(Json(wire::History {
        entries: page.records.into_iter().map(view::entry).collect(),
        before: page.before,
    }))
}

fn digest(value: &str) -> Result<[u8; 32], ApiError> {
    let mut raw = [0; 32];
    hex::decode_to_slice(value, &mut raw).map_err(invalid)?;
    Ok(raw)
}

async fn blob(
    State(app): State<App>,
    Path((id, key)): Path<(Uuid, String)>,
) -> Result<Vec<u8>, ApiError> {
    Ok(app
        .kernel()
        .blob(SessionId(id), BlobRef(digest(&key)?))
        .await?)
}

async fn submit(
    State(app): State<App>,
    Path(id): Path<Uuid>,
    Json(body): Json<wire::Input>,
) -> Reply<wire::Receipt> {
    let upload = tokio::task::spawn_blocking(move || input::normalize(body))
        .await
        .map_err(|e| ApiError::internal("normalize", &e.into()))??;
    let receipt = app
        .kernel()
        .submit_with_media(SessionId(id), upload.input, upload.media)
        .await?;
    Ok(Json(match receipt.status {
        ReceiptStatus::Accepted(seq) => wire::Receipt::Accepted { seq },
        ReceiptStatus::Pending => wire::Receipt::Pending,
        ReceiptStatus::Withdrawn => wire::Receipt::Withdrawn,
        ReceiptStatus::Tombstone => wire::Receipt::Tombstone,
    }))
}

async fn withdraw(
    State(app): State<App>,
    Path(id): Path<Uuid>,
    Json(body): Json<wire::Withdraw>,
) -> Reply<()> {
    Ok(Json(
        app.kernel()
            .withdraw(SessionId(id), ReceiptId(body.receipt_id))
            .await?,
    ))
}

async fn stop(State(app): State<App>, Path(id): Path<Uuid>) -> Reply<()> {
    Ok(Json(app.kernel().stop(SessionId(id)).await?))
}

async fn change_mode(
    State(app): State<App>,
    Path(id): Path<Uuid>,
    Json(mode): Json<wire::Mode>,
) -> Reply<()> {
    let row = app.kernel().head(SessionId(id)).await?;
    let agent = match &row.head.spec.agent {
        AgentRef::Builtin { .. } => SessionAgent::Builtin,
        AgentRef::External { profile } => SessionAgent::External(profile),
    };
    let request = Asked {
        runtime: mode.runtime.or(Some(row.mode.runtime)),
        interaction: mode.interaction.or(Some(row.mode.interaction)),
    };
    let mode = app.requested_mode(agent, request).map_err(invalid)?;
    Ok(Json(app.kernel().change_mode(SessionId(id), mode).await?))
}

async fn preview(State(app): State<App>, Path(id): Path<Uuid>) -> Reply<wire::Purge> {
    Ok(report(app.kernel().purge(SessionId(id), None).await?))
}

async fn purge(
    State(app): State<App>,
    Path(id): Path<Uuid>,
    Json(body): Json<wire::Confirm>,
) -> Reply<wire::Purge> {
    let confirm = PreviewDigest(digest(&body.digest)?);
    Ok(report(
        app.kernel().purge(SessionId(id), Some(confirm)).await?,
    ))
}

fn report(row: PurgeReport) -> Json<wire::Purge> {
    let ids = |ids: Vec<SessionId>| ids.into_iter().map(|s| s.0).collect();
    Json(wire::Purge {
        root: row.root.0,
        sessions: ids(row.sessions),
        forks: ids(row.forks),
        memories: row.memories,
        blocked: ids(row.blocked),
        digest: hex::encode(row.digest.0),
        visibility_epoch: row.visibility_epoch.0,
        purged: row.purged,
    })
}

async fn gate(
    State(app): State<App>,
    Path(id): Path<Uuid>,
    Json(action): Json<wire::GateCommand>,
) -> Reply<()> {
    match action {
        wire::GateCommand::Answer { revision, answer } => {
            let choice = match answer {
                wire::Answer::Accept => Answer::Accept,
                wire::Answer::AcceptForSession => Answer::AcceptForSession,
                wire::Answer::Decline => Answer::Decline,
                wire::Answer::Cancel => Answer::Cancel,
                wire::Answer::Text(text) => Answer::Text(text),
            };
            app.kernel().answer(GateId(id), revision, choice).await?;
        }
        wire::GateCommand::Resolve {
            evidence,
            resolution,
        } => {
            let result = match resolution {
                wire::Resolution::Applied => Resolution::Applied,
                wire::Resolution::Absent => Resolution::Absent,
                wire::Resolution::AbandonedWithRisk => Resolution::AbandonedWithRisk,
            };
            app.kernel().resolve(GateId(id), evidence, result).await?;
        }
    }
    Ok(Json(()))
}

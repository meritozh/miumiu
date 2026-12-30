use super::internal;
use super::{input, invalid, view, wire, Composition, Reply, RpcError};
use crate::{
    composition::{SessionAgent, SessionOptions},
    kernel::PreviewDigest,
};

use miumiu_core::{
    entry::{Answer, Resolution},
    permission::Asked,
    session::{BlobRef, GateId, ReceiptId, SessionId},
};
use uuid::Uuid;

pub(crate) async fn all(app: &Composition) -> Result<Vec<wire::Session>, RpcError> {
    Ok(app
        .kernel()
        .sessions()
        .await?
        .into_iter()
        .map(view::session)
        .collect())
}

pub(crate) async fn search(
    app: &Composition,
    query: wire::SessionSearchQuery,
) -> Reply<wire::SessionSearch> {
    Ok(view::search(
        app.kernel()
            .search_sessions(query.query, query.limit.unwrap_or(20))
            .await?,
    ))
}

pub(crate) async fn read(app: &Composition, id: Uuid) -> Reply<wire::Session> {
    Ok(view::session(app.kernel().head(SessionId(id)).await?))
}

pub(crate) async fn capabilities(
    app: &Composition,
    session_id: SessionId,
) -> Reply<miumiu_core::capabilities::SessionCapabilities> {
    Ok(app.session_capabilities(session_id).await?)
}

fn asked(mode: wire::Mode) -> Asked {
    Asked {
        runtime: mode.runtime,
        interaction: mode.interaction,
    }
}

pub(crate) async fn open(app: &Composition, request: wire::Open) -> Reply<Uuid> {
    if let (Some(fork), None) = (&request.fork, &request.options) {
        return Ok(app.kernel().fork(SessionId(fork.session), fork.at).await?.0);
    }
    let options = request.options.unwrap_or_default();
    let project = match options.project_id {
        Some(id) => Some(app.project(id).await?.record),
        None => None,
    };
    let agent = match &options.agent {
        wire::Agent::Builtin => SessionAgent::Builtin,
        wire::Agent::Pinned {
            model,
            reasoning_effort,
        } => SessionAgent::Pinned {
            model,
            reasoning_effort: *reasoning_effort,
        },
        wire::Agent::External { profile } => SessionAgent::External(profile),
    };
    let open = app
        .prepare_session(SessionOptions {
            agent,
            mode: asked(options.mode),
            memory: options.memory,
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
    Ok(id.0)
}

pub(crate) async fn title(app: &Composition, id: Uuid, body: wire::Title) -> Reply<()> {
    Ok(app.kernel().set_title(SessionId(id), body.title).await?)
}

pub(crate) async fn history(
    app: &Composition,
    id: Uuid,
    q: wire::HistoryQuery,
) -> Reply<wire::History> {
    let page = app
        .kernel()
        .history(SessionId(id), q.before, q.limit.unwrap_or(64))
        .await?;
    Ok(view::history(page))
}

fn digest(value: &str) -> Result<[u8; 32], RpcError> {
    let mut raw = [0; 32];
    hex::decode_to_slice(value, &mut raw).map_err(invalid)?;
    Ok(raw)
}

pub(crate) async fn blob(app: &Composition, id: Uuid, key: String) -> Reply<Vec<u8>> {
    Ok(app
        .kernel()
        .blob(SessionId(id), BlobRef(digest(&key)?))
        .await?)
}

pub(crate) async fn submit(
    app: &Composition,
    id: Uuid,
    body: wire::rpc::Input,
) -> Reply<wire::Receipt> {
    let upload = tokio::task::spawn_blocking(move || input::normalize(body))
        .await
        .map_err(|e| internal("normalize", &e))??;
    let receipt = app
        .kernel()
        .submit_with_media(SessionId(id), upload.input, upload.media)
        .await?;
    Ok(view::receipt(receipt.status))
}

pub(crate) async fn withdraw(app: &Composition, id: Uuid, body: wire::Withdraw) -> Reply<()> {
    Ok(app
        .kernel()
        .withdraw(SessionId(id), ReceiptId(body.receipt_id))
        .await?)
}

pub(crate) async fn stop(app: &Composition, id: Uuid) -> Reply<()> {
    Ok(app.kernel().stop(SessionId(id)).await?)
}

pub(crate) async fn change_mode(
    app: &Composition,
    id: Uuid,
    mode: wire::Mode,
) -> Reply<wire::ModeChange> {
    use miumiu_core::decide::Rejection;
    match app.kernel().change_mode(SessionId(id), asked(mode)).await {
        Ok(()) => Ok(wire::ModeChange::Applied),
        Err(crate::kernel::Error::Rejected(Rejection::NeedsBranch(mode))) => {
            Ok(wire::ModeChange::NeedsBranch { mode })
        }
        Err(error) => Err(error.into()),
    }
}

pub(crate) async fn set_agent_option(
    app: &Composition,
    id: Uuid,
    option: String,
    value: Option<miumiu_core::AgentOptionValue>,
) -> Reply<()> {
    Ok(app
        .kernel()
        .set_agent_option(SessionId(id), option, value)
        .await?)
}

pub(crate) async fn preview(app: &Composition, id: Uuid) -> Reply<wire::Purge> {
    Ok(view::purge(app.kernel().purge(SessionId(id), None).await?))
}

pub(crate) async fn purge(app: &Composition, id: Uuid, body: wire::Confirm) -> Reply<wire::Purge> {
    let confirm = PreviewDigest(digest(&body.digest)?);
    Ok(view::purge(
        app.kernel().purge(SessionId(id), Some(confirm)).await?,
    ))
}

pub(crate) async fn gate(app: &Composition, id: Uuid, action: wire::GateCommand) -> Reply<()> {
    match action {
        wire::GateCommand::Answer { revision, answer } => {
            let choice = match answer {
                wire::Answer::Accept => Answer::Accept,
                wire::Answer::AcceptForSession => Answer::AcceptForSession,
                wire::Answer::Decline => Answer::Decline,
                wire::Answer::DeclineWithReason(reason) => Answer::DeclineWithReason(reason),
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
    Ok(())
}

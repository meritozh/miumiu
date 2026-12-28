//! One tracked task per subscription. A stalled socket can hold one
//! frame in the queue. The kernel coalesces previews and reads the next
//! durable page after the last sequence, even if notifications collapsed.
use super::{wire, ApiError, App};
use crate::kernel;
use crate::rpc::watch as frames;
use axum::response::{IntoResponse, Response};
use axum::{
    extract::{Path, Query, State},
    response::sse::{Event, KeepAlive, Sse},
    routing::get,
    Router,
};
use futures::{Stream, StreamExt};
use miumiu_core::session::SessionId;
use serde::Serialize;
use std::convert::Infallible;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use uuid::Uuid;

pub(super) fn routes() -> Router<App> {
    Router::new()
        .route("/v2/sessions/{id}/watch", get(watch))
        .route("/v2/inbox/watch", get(inbox))
}

fn cursor(query: wire::WatchQuery) -> Option<wire::Cursor> {
    Some(wire::Cursor {
        era: query.era?,
        cursor: query.from?,
    })
}

async fn watch(
    State(app): State<App>,
    Path(id): Path<Uuid>,
    Query(q): Query<wire::WatchQuery>,
) -> Result<Response, ApiError> {
    let id = SessionId(id);
    app.kernel()
        .head(id)
        .await
        .map_err(wire::rpc::RpcError::from)?;
    Ok(feed(&app, frames::session(&app, id, cursor(q))))
}

async fn inbox(State(app): State<App>, Query(q): Query<wire::WatchQuery>) -> Response {
    feed(&app, frames::inbox(&app, cursor(q)))
}

fn feed<T: Serialize + Send + 'static>(
    app: &App,
    frames: impl Stream<Item = kernel::Result<T>> + Send + 'static,
) -> Response {
    let (tx, rx) = mpsc::channel(1);
    app.spawn(move |stop| async move {
        tokio::select! {
            biased;
            _=stop.cancelled()=>{},
            _=tx.closed()=>{},
            _=write_frames(&tx,frames)=>{},
        }
    });
    Sse::new(ReceiverStream::new(rx))
        .keep_alive(KeepAlive::default())
        .into_response()
}

fn encode<T: Serialize>(frame: kernel::Result<T>) -> anyhow::Result<Event> {
    let data = serde_json::to_string(&frame?)?;
    anyhow::ensure!(
        data.len() + 16 <= wire::MAX_FRAME_BYTES,
        "frame exceeds transport budget"
    );
    Ok(Event::default().data(data))
}

async fn write_frames<T: Serialize>(
    tx: &mpsc::Sender<Result<Event, Infallible>>,
    frames: impl Stream<Item = kernel::Result<T>>,
) {
    tokio::pin!(frames);
    while let Some(frame) = frames.next().await {
        let event = match encode(frame) {
            Ok(event) => event,
            Err(error) => {
                tracing::warn!(%error,"closing daemon subscription");
                let _ = tx
                    .send(Ok(Event::default()
                        .event("error")
                        .data("subscription failed")))
                    .await;
                return;
            }
        };
        if tx.send(Ok(event)).await.is_err() {
            return;
        }
    }
}

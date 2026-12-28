//! One bounded queue per subscription. Only a session's draft-only tail
//! can be overwritten. An inbox hint can change even at the same cursor.
use super::id;
use crate::tokio_rt;
use crate::{current_host, host::Connection};
use futures::{stream::BoxStream, TryStreamExt};
use miumiu_client::{
    rpc::{Reply as Result, RpcError as Error},
    Cursor, Frame,
};
use nsh_core::element::{CallCx, Callback, Stop};
use serde::Serialize;
use serde_json::json;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use tokio::sync::{mpsc, oneshot, Mutex};

const QUEUE_SIZE: usize = 4;

type Preview = Arc<Mutex<Option<String>>>;
type Feed<T> = BoxStream<'static, Result<Frame<T>>>;

enum Event {
    Frame(String),
    Preview(Preview),
    Recovery(String, oneshot::Sender<()>),
}

struct Queued {
    obsolete: Arc<AtomicBool>,
    event: Event,
}

impl Queued {
    async fn deliver(self, callback: &Callback<String>) -> std::result::Result<(), String> {
        let (json, ack) = match self.event {
            Event::Frame(json) => (json, None),
            Event::Preview(slot) => (slot.lock().await.take().expect("queued preview"), None),
            Event::Recovery(json, ack) => (json, Some(ack)),
        };
        if self.obsolete.load(Ordering::Acquire) {
            return Ok(());
        }
        // Await JS settlement. Posting without waiting would simply move the
        // unbounded backlog into the engine, past our queue's limit.
        callback.call_async(json).await?;
        if let Some(ack) = ack {
            let _ = ack.send(());
        }
        Ok(())
    }
}

/// Everything queued from one client stream. Overflow invalidates the
/// entire batch without locking or draining the engine's receiver.
#[derive(Default)]
struct Batch {
    obsolete: Arc<AtomicBool>,
    preview: Option<Preview>,
}

impl Batch {
    async fn next(&mut self, json: String, draft: bool) -> Option<Queued> {
        let event = if draft {
            let slot = self.preview.get_or_insert_with(Preview::default);
            if slot.lock().await.replace(json).is_some() {
                return None;
            }
            Event::Preview(slot.clone())
        } else {
            self.preview = None;
            Event::Frame(json)
        };
        Some(Queued {
            obsolete: self.obsolete.clone(),
            event,
        })
    }

    /// The client requires a snapshot when opening without a cursor.
    /// Wait for JS to apply it before reading the next burst.
    async fn recover<T: Serialize>(
        &self,
        tx: &mpsc::Sender<Queued>,
        stream: &mut Feed<T>,
    ) -> Result<()> {
        let snapshot = stream
            .try_next()
            .await?
            .ok_or(Error::InvalidInput("missing recovery snapshot".into()))?;
        let json = encode(&snapshot)?;
        drop(snapshot);
        let (ack, delivered) = oneshot::channel();
        let recovery = Queued {
            obsolete: self.obsolete.clone(),
            event: Event::Recovery(json, ack),
        };
        // Dropping the receiver cancels the reader, including this wait.
        if tx.send(recovery).await.is_ok() {
            let _ = delivered.await;
        }
        Ok(())
    }
}

async fn read<T: Serialize + Send>(
    tx: &mpsc::Sender<Queued>,
    subscribe: impl Fn(Option<Cursor>) -> Feed<T>,
    from: Option<Cursor>,
    preview: fn(&Frame<T>) -> bool,
) -> Result<()> {
    let mut stream = subscribe(from);
    let mut batch = Batch::default();
    while let Some(frame) = stream.try_next().await? {
        let draft = preview(&frame);
        let json = encode(&frame)?;
        drop(frame);
        let Some(item) = batch.next(json, draft).await else {
            continue;
        };
        match tx.try_send(item) {
            Ok(()) => continue,
            Err(mpsc::error::TrySendError::Closed(_)) => return Ok(()),
            Err(mpsc::error::TrySendError::Full(_)) => {}
        }
        // The client's cursor includes frames JS has not seen. Throw away
        // both that connection and its pending deliveries, never resume it.
        batch.obsolete.store(true, Ordering::Release);
        drop(stream);
        batch = Batch::default();
        stream = subscribe(None);
        batch.recover(tx, &mut stream).await?;
    }
    Err(Error::InvalidInput("watch ended unexpectedly".into()))
}

fn encode<T: Serialize>(value: &T) -> Result<String> {
    serde_json::to_string(value).map_err(|e| Error::Internal(e.to_string()))
}

async fn produce(
    connection: Arc<Connection>,
    tx: &mpsc::Sender<Queued>,
    session: Option<String>,
    from: Option<String>,
) -> Result<()> {
    let from = from
        .as_deref()
        .map(serde_json::from_str)
        .transpose()
        .map_err(|_| Error::InvalidInput("invalid watch cursor".into()))?;
    let session = session.as_deref().map(id).transpose()?;
    let client = &connection.client;
    match session {
        Some(session) => {
            read(
                tx,
                |from| client.watch(session, from),
                from,
                |frame| frame.previous == Some(frame.cursor) && frame.data.entries.is_empty(),
            )
            .await
        }
        None => read(tx, |from| client.inbox(from), from, |_| false).await,
    }
}

async fn listen(
    pending: impl std::future::Future<Output = Result<Connection>>,
    session: Option<String>,
    from: Option<String>,
    callback: Callback<String>,
) -> std::result::Result<(), String> {
    let connection = match pending.await {
        Ok(c) => Arc::new(c),
        Err(e) => {
            return callback
                .call_async(json!({"type":"stream_error","message":e.to_string()}).to_string())
                .await
        }
    };
    let source = connection.clone();
    let (tx, mut rx) = mpsc::channel(QUEUE_SIZE);
    let reader = tokio_rt().spawn(async move {
        tokio::select! {
            biased;
            _ = tx.closed() => Ok(()),
            result = produce(source,&tx, session, from) => result,
        }
    });
    while let Some(item) = rx.recv().await {
        if !connection.current() {
            return Ok(());
        }
        item.deliver(&callback).await?;
    }
    // A terminal failure follows queued frames only for the current generation.
    let error = match reader.await {
        Ok(Ok(())) => return Ok(()),
        Ok(Err(error)) => error.to_string(),
        Err(error) => error.to_string(),
    };
    if !connection.current() {
        return Ok(());
    }
    callback
        .call_async(json!({"type":"stream_error","message":error}).to_string())
        .await
}

pub(crate) fn start(
    session: Option<String>,
    from: Option<String>,
    callback: Callback<String>,
    cx: CallCx<'_>,
) -> Stop {
    listen_until_stopped(
        cx,
        listen(current_host().connection(), session, from, callback),
    )
}

pub(crate) fn listen_until_stopped(
    cx: CallCx<'_>,
    work: impl std::future::Future<Output = std::result::Result<(), String>> + 'static,
) -> Stop {
    let (stop, stopped) = oneshot::channel();
    cx.start(async move {
        tokio::select! {
            biased;
            _ = stopped => {}
            result = work => {
                if let Err(error) = result {
                    tracing::warn!(%error, "desktop watch callback failed");
                }
            }
        }
    });
    Stop::new(move || {
        let _ = stop.send(());
    })
}

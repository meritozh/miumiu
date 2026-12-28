//! Credit is consumed before pulling a page. An idle stream holds no page,
//! snapshot or kernel lease. Its output queue is separate from control.
use super::{convert, watch, Composition, Reply};
use futures::{stream::BoxStream, StreamExt};
use miumiu_client::rpc::{ServerFrame, StreamEndReason, StreamEvent, StreamTopic};
use miumiu_core::session::SessionId;
use std::sync::Arc;
use tokio::sync::{mpsc, Semaphore};
use tokio_util::sync::CancellationToken;

pub(super) struct Subscription {
    stop: CancellationToken,
    credit: Arc<Semaphore>,
}

impl Subscription {
    pub(super) fn new() -> Self {
        Self {
            stop: CancellationToken::new(),
            credit: Arc::new(Semaphore::new(0)),
        }
    }

    pub(super) fn grant(&self, permits: u32) -> anyhow::Result<()> {
        let permits = permits as usize;
        anyhow::ensure!(
            permits <= Semaphore::MAX_PERMITS - self.credit.available_permits(),
            "stream credit overflow"
        );
        self.credit.add_permits(permits);
        Ok(())
    }

    pub(super) fn cancel(&self) {
        self.stop.cancel();
    }

    pub(super) fn run(
        &self,
        app: &Composition,
        stream_id: u64,
        topic: StreamTopic,
        output: mpsc::Sender<ServerFrame>,
    ) -> impl std::future::Future<Output = ()> + Send + 'static {
        let stop = self.stop.clone();
        let credit = self.credit.clone();
        let mut events: BoxStream<'static, Reply<StreamEvent>> = match topic {
            StreamTopic::SessionWatch { session_id, from } => {
                watch::session(app, SessionId(session_id), from)
                    .map(|frame| convert::session_event(frame?))
                    .boxed()
            }
            StreamTopic::InboxWatch { from } => watch::inbox(app, from)
                .map(|frame| Ok(convert::inbox_event(frame?)))
                .boxed(),
        };
        async move {
            let reason = tokio::select! {
                biased;
                _ = stop.cancelled() => StreamEndReason::Cancelled,
                reason = publish(stream_id,&credit,&mut events,&output) => reason,
            };
            // Keep the end marker behind any already-queued item.
            let _ = output
                .send(ServerFrame::StreamEnd { stream_id, reason })
                .await;
        }
    }
}

async fn publish(
    stream_id: u64,
    credit: &Semaphore,
    events: &mut BoxStream<'static, Reply<StreamEvent>>,
    output: &mpsc::Sender<ServerFrame>,
) -> StreamEndReason {
    while let Ok(permit) = credit.acquire().await {
        permit.forget();
        let item = match events.next().await {
            Some(Ok(item)) => item,
            Some(Err(error)) => return StreamEndReason::Error(error),
            None => return StreamEndReason::Finished,
        };
        if output
            .send(ServerFrame::StreamItem { stream_id, item })
            .await
            .is_err()
        {
            return StreamEndReason::Cancelled;
        }
    }
    StreamEndReason::Cancelled
}

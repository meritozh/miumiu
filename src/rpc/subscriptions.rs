//! Credit is consumed before pulling a page. An idle stream holds no page,
//! snapshot or kernel lease. Its output queue is separate from control.
use super::{convert, watch, Composition, Reply};
use futures::{stream::BoxStream, StreamExt};
use miumiu_client::rpc::{
    EncodedFrame, RpcError, ServerFrame, StreamEndReason, StreamEvent, StreamTopic,
};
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
        output: mpsc::Sender<EncodedFrame>,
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
                .send(EncodedFrame::stream_end(stream_id, reason))
                .await;
        }
    }
}

async fn publish(
    stream_id: u64,
    credit: &Semaphore,
    events: &mut BoxStream<'static, Reply<StreamEvent>>,
    output: &mpsc::Sender<EncodedFrame>,
) -> StreamEndReason {
    while let Ok(permit) = credit.acquire().await {
        permit.forget();
        let item = match events.next().await {
            Some(Ok(item)) => item,
            Some(Err(error)) => return StreamEndReason::Error(error),
            None => return StreamEndReason::Finished,
        };
        let frame = match EncodedFrame::encode(&ServerFrame::StreamItem { stream_id, item }) {
            Ok(frame) => frame,
            Err(error) => return StreamEndReason::Error(RpcError::Internal(error.to_string())),
        };
        if output.send(frame).await.is_err() {
            return StreamEndReason::Cancelled;
        }
    }
    StreamEndReason::Cancelled
}

#[cfg(test)]
mod tests {
    use super::*;
    use miumiu_client::{
        rpc::{SessionUpdate, MAX_FRAME_BYTES},
        Draft, Frame,
    };

    #[tokio::test]
    async fn oversized_item_ends_the_stream_without_waiting_for_more_credit() {
        let item = StreamEvent::Session(Frame {
            era: "e".into(),
            cursor: 1,
            previous: None,
            data: SessionUpdate {
                head: None,
                entries: vec![],
                draft: Some(Draft {
                    turn: 1,
                    text: "x".repeat(MAX_FRAME_BYTES),
                }),
            },
        });
        let mut events = futures::stream::iter([Ok(item)]).boxed();
        let (output, mut reader) = mpsc::channel(1);
        let credit = Semaphore::new(1);
        let reason = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            publish(5, &credit, &mut events, &output),
        )
        .await
        .unwrap();
        assert!(matches!(
            reason,
            StreamEndReason::Error(RpcError::Internal(_))
        ));
        assert!(reader.try_recv().is_err());
    }
}

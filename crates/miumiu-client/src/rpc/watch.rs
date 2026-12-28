//! Validate cursor continuity before delivering public views. A gap discards
//! the stream and requests a fresh snapshot on the same live connection.
use super::{projection, Reply, RpcClient, RpcError, StreamEvent, StreamTopic};
use crate::{Cursor, Frame, InboxFrame, InboxUpdate, SessionFrame, SessionUpdate};
use futures::{
    stream::{self, BoxStream},
    StreamExt,
};
use uuid::Uuid;

type Feed<T> = BoxStream<'static, Reply<T>>;

impl RpcClient {
    pub fn watch(&self, session_id: Uuid, from: Option<Cursor>) -> Feed<SessionFrame> {
        self.frames(
            from,
            move |from| StreamTopic::SessionWatch { session_id, from },
            |event| {
                let StreamEvent::Session(f) = event else {
                    return Err(wrong_topic());
                };
                let data = SessionUpdate {
                    head: f.data.head,
                    entries: f
                        .data
                        .entries
                        .into_iter()
                        .map(projection::entry)
                        .collect::<Reply<_>>()?,
                    draft: f.data.draft,
                };
                Ok(Frame {
                    era: f.era,
                    cursor: f.cursor,
                    previous: f.previous,
                    data,
                })
            },
            move |frame| valid_session(session_id, frame),
        )
    }

    pub fn inbox(&self, from: Option<Cursor>) -> Feed<InboxFrame> {
        self.frames(
            from,
            |from| StreamTopic::InboxWatch { from },
            |event| {
                let StreamEvent::Inbox(f) = event else {
                    return Err(wrong_topic());
                };
                let data = InboxUpdate {
                    gates: f.data.gates.into_iter().map(projection::gate).collect(),
                    hints: f.data.hints,
                };
                Ok(Frame {
                    era: f.era,
                    cursor: f.cursor,
                    previous: f.previous,
                    data,
                })
            },
            |_| true,
        )
    }

    fn frames<T: Send + 'static>(
        &self,
        from: Option<Cursor>,
        topic: impl Fn(Option<Cursor>) -> StreamTopic + Send + Sync + 'static,
        decode: fn(StreamEvent) -> Reply<Frame<T>>,
        valid: impl Fn(&Frame<T>) -> bool + Send + Sync + 'static,
    ) -> Feed<Frame<T>> {
        let client = self.clone();
        stream::try_unfold(
            (client, topic, valid, from, None),
            move |(client, topic, valid, mut from, mut reader)| async move {
                loop {
                    let subscription = match reader.as_mut() {
                        Some(reader) => reader,
                        None => reader.insert(client.subscribe(topic(from.clone()))?),
                    };
                    let Some(event) = subscription.recv().await? else {
                        return Ok(None);
                    };
                    let frame = decode(event)?;
                    if follows(from.as_ref(), &frame) && valid(&frame) {
                        let next = frame.position();
                        return Ok(Some((frame, (client, topic, valid, Some(next), reader))));
                    }
                    if from.is_none() {
                        return Err(RpcError::InvalidInput("invalid initial snapshot".into()));
                    }
                    from = None;
                    reader = None;
                }
            },
        )
        .boxed()
    }
}

fn wrong_topic() -> RpcError {
    RpcError::Internal("unexpected RPC stream topic".into())
}

fn follows<T>(from: Option<&Cursor>, frame: &Frame<T>) -> bool {
    !frame.era.is_empty()
        && frame.previous.is_none_or(|previous| {
            from.is_some_and(|last| {
                last.era == frame.era && last.cursor == previous && previous <= frame.cursor
            })
        })
}
fn valid_session(session: Uuid, frame: &SessionFrame) -> bool {
    let mut seq = match (&frame.data.head, frame.previous) {
        (Some(head), None) if head.id == session => {
            let Some(start) = frame.cursor.checked_sub(frame.data.entries.len() as u64) else {
                return false;
            };
            if start < head.visible_from.saturating_sub(1)
                || (frame.data.entries.is_empty() && start >= head.visible_from)
            {
                return false;
            }
            start
        }
        (None, Some(previous)) => previous,
        _ => return false,
    };
    for entry in &frame.data.entries {
        if seq.checked_add(1) != Some(entry.seq) {
            return false;
        }
        seq = entry.seq;
    }
    seq == frame.cursor
}

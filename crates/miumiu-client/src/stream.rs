//! Pull-driven SSE. Dropping the stream releases the socket and the backoff
//! timer. No detached reader, event queue or implicit turn cancellation.
use crate::{connection::successful, *};
use bytes::Bytes;
use futures::{
    stream::{self, BoxStream},
    StreamExt,
};
use reqwest::{Method, Response};
use serde::de::DeserializeOwned;
use std::time::Duration;
use uuid::Uuid;

const FIRST_RETRY: Duration = Duration::from_millis(100);
const MAX_RETRY: Duration = Duration::from_secs(5);

enum Reconnect {
    Resume,
    Snapshot,
}

impl Client {
    pub fn watch(
        &self,
        session: Uuid,
        from: Option<Cursor>,
    ) -> BoxStream<'static, Result<SessionFrame>> {
        self.subscribe(
            format!("/v2/sessions/{session}/watch"),
            from,
            Reconnect::Resume,
            move |frame| valid_session(session, frame),
        )
    }

    pub fn inbox(&self, from: Option<Cursor>) -> BoxStream<'static, Result<InboxFrame>> {
        // A daemon restart can reset the settings revision without changing
        // the store era or cursor. Invalidate those views on every reconnect.
        self.subscribe("/v2/inbox/watch".into(), from, Reconnect::Snapshot, |_| {
            true
        })
    }

    fn subscribe<T: DeserializeOwned + Send + 'static>(
        &self,
        path: String,
        from: Option<Cursor>,
        reconnect: Reconnect,
        validate: impl Fn(&Frame<T>) -> bool + Send + Sync + 'static,
    ) -> BoxStream<'static, Result<Frame<T>>> {
        let subscription = Subscription {
            client: self.clone(),
            path,
            from,
            reconnect,
            reader: None,
            retry: Duration::ZERO,
        };
        stream::try_unfold((subscription, validate), |(mut sub, validate)| async move {
            let frame = sub.next(&validate).await?;
            Ok(Some((frame, (sub, validate))))
        })
        .boxed()
    }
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

struct Subscription {
    client: Client,
    path: String,
    from: Option<Cursor>,
    reconnect: Reconnect,
    reader: Option<Reader>,
    retry: Duration,
}

impl Subscription {
    async fn next<T: DeserializeOwned>(
        &mut self,
        validate: impl Fn(&Frame<T>) -> bool,
    ) -> Result<Frame<T>> {
        loop {
            match self.read::<T>().await {
                Ok(Some(frame)) if self.follows(&frame) && validate(&frame) => {
                    self.from = Some(frame.position());
                    self.retry = Duration::ZERO;
                    return Ok(frame);
                }
                Ok(Some(_)) if self.from.is_none() => {
                    return Err(Error::Protocol("invalid initial snapshot"))
                }
                // A gap invalidates this connection, including any buffered deltas.
                Ok(Some(_)) => self.from = None,
                Ok(None) => {}
                Err(error) if error.transient() => {}
                Err(error) => return Err(error),
            }
            self.reader = None;
            if matches!(self.reconnect, Reconnect::Snapshot) {
                self.from = None;
            }
            self.retry = (self.retry * 2).clamp(FIRST_RETRY, MAX_RETRY);
        }
    }

    fn follows<T>(&self, frame: &Frame<T>) -> bool {
        if frame.era.is_empty() {
            return false;
        }
        let Some(previous) = frame.previous else {
            return true;
        };
        self.from.as_ref().is_some_and(|last| {
            last.era == frame.era && last.cursor == previous && previous <= frame.cursor
        })
    }

    async fn read<T: DeserializeOwned>(&mut self) -> Result<Option<Frame<T>>> {
        if self.reader.is_none() {
            if !self.retry.is_zero() {
                tokio::time::sleep(self.retry).await;
                self.client.health().await?;
            }
            let mut request = self.client.request(Method::GET, &self.path);
            if let Some(last) = &self.from {
                request = request.query(&WatchQuery {
                    era: Some(last.era.clone()),
                    from: Some(last.cursor),
                });
            }
            let response = successful(request.send().await?).await?;
            self.reader = Some(Reader {
                response,
                chunk: Bytes::new(),
                buffer: Vec::new(),
            });
        }
        self.reader.as_mut().expect("connected").read().await
    }
}

fn sse_fields(frame: &str) -> (&str, Option<String>) {
    let mut event_type = "";
    let mut data: Option<String> = None;
    for line in frame.split('\n') {
        if let Some(value) = line.strip_prefix("event:") {
            event_type = value.trim();
        } else if let Some(value) = line
            .strip_prefix("data:")
            .or_else(|| (line == "data").then_some(""))
        {
            let value = value.strip_prefix(' ').unwrap_or(value);
            match &mut data {
                Some(existing) => {
                    existing.push('\n');
                    existing.push_str(value);
                }
                None => data = Some(value.to_owned()),
            }
        }
    }
    // Axum omits the data field entirely for `.data("")`. Only these
    // payload types permit an empty value; unnamed heartbeats stay ignored.
    if data.is_none() && matches!(event_type, "text_delta" | "reasoning") {
        data = Some(String::new());
    }
    (event_type, data)
}

struct Reader {
    response: Response,
    chunk: Bytes,
    buffer: Vec<u8>,
}

impl Reader {
    async fn read<T: DeserializeOwned>(&mut self) -> Result<Option<Frame<T>>> {
        loop {
            if self.chunk.is_empty() {
                let Some(chunk) = self.response.chunk().await? else {
                    return Ok(None);
                };
                self.chunk = chunk;
            }
            // Split at newlines, including when a UTF-8 character or CRLF
            // straddles HTTP chunks. Charge bytes to one event at a time.
            let n = self
                .chunk
                .iter()
                .position(|b| *b == b'\n')
                .map_or(self.chunk.len(), |i| i + 1);
            if n > MAX_FRAME_BYTES - self.buffer.len() {
                return Err(Error::Protocol("SSE frame exceeds byte limit"));
            }
            self.buffer.extend_from_slice(&self.chunk.split_to(n));
            if !self.buffer.ends_with(b"\n\n") && !self.buffer.ends_with(b"\r\n\r\n") {
                continue;
            }
            let text = std::str::from_utf8(&self.buffer)
                .map_err(|_| Error::Protocol("invalid SSE text"))?;
            let (event, data) = sse_fields(text);
            let Some(payload) = data else {
                self.buffer.clear();
                continue;
            };
            if event == "error" {
                return Err(Error::Protocol("daemon stopped subscription"));
            }
            let frame = serde_json::from_str(&payload)?;
            self.buffer.clear();
            return Ok(Some(frame));
        }
    }
}

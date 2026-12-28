//! Shared HTTP client, byte-buffered SSE framing, and multimodal image helpers.

use std::collections::VecDeque;
use std::pin::Pin;
use std::time::Duration;

use base64::Engine;
use futures::{Stream, StreamExt};
use miumiu_core::llm::ImageSource;
use miumiu_core::model::ModelError;

const MAX_ERROR_BODY_BYTES: usize = 4_096;
/// A stream that delivers no bytes for this long is treated as stalled. Providers send
/// keep-alive events well within it; without a bound a hung connection would block a
/// delegated run until its deadline, or forever without one.
const STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(300);

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SseEvent {
    pub event: Option<String>,
    pub data: String,
}

#[derive(Default)]
pub(crate) struct SseParser {
    buf: Vec<u8>,
    frame: SseFrame,
}

#[derive(Default)]
struct SseFrame {
    event: Option<String>,
    data: Vec<String>,
}

impl SseParser {
    pub(crate) fn feed(&mut self, bytes: &[u8]) -> Result<Vec<SseEvent>, ModelError> {
        self.buf.extend_from_slice(bytes);
        let mut out = Vec::new();
        let mut consumed = 0;
        while let Some(rel) = self.buf[consumed..].iter().position(|&b| b == b'\n') {
            let line_end = consumed + rel;
            let raw_line = self.buf[consumed..line_end]
                .strip_suffix(b"\r")
                .unwrap_or(&self.buf[consumed..line_end]);
            let line = std::str::from_utf8(raw_line)
                .map_err(|error| ModelError::Stream(format!("invalid UTF-8 in SSE frame: {error}")))?;
            self.frame.process_line(line, &mut out);
            consumed = line_end + 1;
        }
        if consumed > 0 {
            self.buf.drain(..consumed);
        }
        Ok(out)
    }

    pub(crate) fn finish(&mut self) -> Result<Option<SseEvent>, ModelError> {
        let mut out = Vec::new();
        if !self.buf.is_empty() {
            let tail = std::mem::take(&mut self.buf);
            let raw_line = tail.strip_suffix(b"\r").unwrap_or(&tail);
            let line = std::str::from_utf8(raw_line)
                .map_err(|error| ModelError::Stream(format!("invalid UTF-8 at SSE EOF: {error}")))?;
            self.frame.process_line(line, &mut out);
        }
        self.frame.flush(&mut out);
        Ok(out.into_iter().next())
    }
}

impl SseFrame {
    fn process_line(&mut self, line: &str, out: &mut Vec<SseEvent>) {
        if line.is_empty() {
            self.flush(out);
            return;
        }
        if line.starts_with(':') {
            return;
        }
        let (field, value) = match line.split_once(':') {
            Some((field, rest)) => (field, rest.strip_prefix(' ').unwrap_or(rest)),
            None => (line, ""),
        };
        match field {
            "event" => self.event = Some(value.to_owned()),
            "data" => self.data.push(value.to_owned()),
            _ => {}
        }
    }

    fn flush(&mut self, out: &mut Vec<SseEvent>) {
        if self.data.is_empty() {
            self.event = None;
            return;
        }
        let data = std::mem::take(&mut self.data).join("\n");
        let event = self.event.take();
        if data.trim() == "[DONE]" {
            return;
        }
        out.push(SseEvent { event, data });
    }
}

pub(crate) fn sse_events(
    response: reqwest::Response,
) -> Pin<Box<dyn Stream<Item = Result<SseEvent, ModelError>> + Send>> {
    struct State<S> {
        bytes: S,
        parser: SseParser,
        pending: VecDeque<SseEvent>,
        done: bool,
    }

    let state = State {
        bytes: response.bytes_stream(),
        parser: SseParser::default(),
        pending: VecDeque::new(),
        done: false,
    };

    Box::pin(futures::stream::unfold(state, |mut state| async move {
        loop {
            if let Some(event) = state.pending.pop_front() {
                return Some((Ok(event), state));
            }
            if state.done {
                return None;
            }
            let Ok(next) = tokio::time::timeout(STREAM_IDLE_TIMEOUT, state.bytes.next()).await else {
                state.done = true;
                return Some((
                    Err(ModelError::Stream(format!(
                        "no stream data for {}s",
                        STREAM_IDLE_TIMEOUT.as_secs()
                    ))),
                    state,
                ));
            };
            match next {
                Some(Ok(chunk)) => match state.parser.feed(&chunk) {
                    Ok(events) => state.pending.extend(events),
                    Err(error) => {
                        state.done = true;
                        return Some((Err(error), state));
                    }
                },
                Some(Err(error)) => {
                    state.done = true;
                    return Some((Err(ModelError::Stream(error.to_string())), state));
                }
                None => {
                    state.done = true;
                    match state.parser.finish() {
                        Ok(Some(event)) => state.pending.push_back(event),
                        Ok(None) => return None,
                        Err(error) => return Some((Err(error), state)),
                    }
                }
            }
        }
    }))
}

pub(crate) fn build_http_client() -> Result<reqwest::Client, ModelError> {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(15))
        .build()
        .map_err(|error| ModelError::Transport(format!("failed to build HTTP client: {error}")))
}

pub(crate) async fn check_http_status(
    response: reqwest::Response,
) -> Result<reqwest::Response, ModelError> {
    if response.status().is_success() {
        return Ok(response);
    }
    let status = response.status().as_u16();
    let retry_after_ms = response
        .headers()
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(|text| text.trim().parse::<u64>().ok())
        .map(|secs| secs.saturating_mul(1_000));

    let body = response
        .bytes()
        .await
        .map_err(|error| ModelError::Transport(format!("failed to read HTTP {status} body: {error}")))?;
    let bounded = &body[..body.len().min(MAX_ERROR_BODY_BYTES)];
    let raw = String::from_utf8_lossy(bounded).trim().to_owned();
    let message = extract_error_message(&raw).unwrap_or_else(|| {
        if raw.is_empty() {
            format!("HTTP {status}")
        } else {
            raw
        }
    });
    Err(ModelError::Http {
        status,
        message,
        retry_after_ms,
    })
}

fn extract_error_message(raw: &str) -> Option<String> {
    let json: serde_json::Value = serde_json::from_str(raw).ok()?;
    json.get("error")
        .and_then(|err| err.get("message").and_then(serde_json::Value::as_str))
        .or_else(|| json.get("message").and_then(serde_json::Value::as_str))
        .or_else(|| json.get("detail").and_then(serde_json::Value::as_str))
        .map(str::to_owned)
}

pub(crate) fn resolve_image_base64(source: &ImageSource) -> Result<(String, String), ModelError> {
    match source {
        ImageSource::LocalPath { path } => {
            let bytes = std::fs::read(path).map_err(|error| {
                ModelError::InvalidRequest(format!("failed to read image at {path}: {error}"))
            })?;
            let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
            let mime = path
                .rsplit('.')
                .next()
                .and_then(canonical_image_mime)
                .unwrap_or("image/png")
                .to_owned();
            Ok((mime, b64))
        }
        ImageSource::DataUrl { data_url } => parse_data_url(data_url),
        ImageSource::Base64 { mime_type, data } => {
            let mime = canonical_image_mime(mime_type).unwrap_or(mime_type.trim());
            if mime.is_empty() {
                return Err(ModelError::InvalidRequest(
                    "base64 image missing media type".into(),
                ));
            }
            Ok((mime.to_owned(), data.clone()))
        }
    }
}

fn parse_data_url(data_url: &str) -> Result<(String, String), ModelError> {
    let rest = data_url.strip_prefix("data:").ok_or_else(|| {
        ModelError::InvalidRequest("data URL missing `data:` prefix".into())
    })?;
    let (header, payload) = rest.split_once(',').ok_or_else(|| {
        ModelError::InvalidRequest("data URL missing payload".into())
    })?;
    if !header.contains("base64") {
        return Err(ModelError::InvalidRequest(
            "data URL is not base64-encoded; only base64 payloads are supported".into(),
        ));
    }
    let mime = header
        .split(';')
        .next()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or("application/octet-stream")
        .trim()
        .to_owned();
    Ok((mime, payload.to_owned()))
}

fn canonical_image_mime(value: &str) -> Option<&'static str> {
    match value.trim().to_ascii_lowercase().as_str() {
        "image/jpeg" | "image/jpg" | "jpeg" | "jpg" => Some("image/jpeg"),
        "image/png" | "png" => Some("image/png"),
        "image/gif" | "gif" => Some("image/gif"),
        "image/webp" | "webp" => Some("image/webp"),
        "image/heic" | "heic" => Some("image/heic"),
        "image/heif" | "heif" => Some("image/heif"),
        "image/svg+xml" | "image/svg" | "svg" => Some("image/svg+xml"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn a_stalled_stream_ends_with_a_transient_stream_error() {
        let chunks = futures::stream::once(async { Ok::<_, std::io::Error>(b"data: {\"a\":1}\n\n".to_vec()) })
            .chain(futures::stream::pending());
        let response = reqwest::Response::from(
            http::Response::builder().status(200).body(reqwest::Body::wrap_stream(chunks)).unwrap(),
        );
        let mut events = sse_events(response);
        assert_eq!(events.next().await.unwrap().unwrap().data, "{\"a\":1}");
        let stalled = events.next().await.unwrap().unwrap_err();
        assert!(matches!(&stalled, ModelError::Stream(m) if m.contains("no stream data")) && stalled.is_transient());
        assert!(events.next().await.is_none());
    }

    #[test]
    fn sse_parser_handles_split_utf8_crlf_multiline_and_done() {
        let mut parser = SseParser::default();
        let raw = concat!(
            ": keepalive\r\n",
            "event: delta\r\n",
            "data: 你好\r\n",
            "data: 世界\r\n\r\n",
            "data: [DONE]\n\n",
            "data: tail-without-newline"
        )
        .as_bytes();

        // Feed 1 byte at a time so multi-byte UTF-8 sequences are split across chunks.
        let mut events = Vec::new();
        for byte in raw.chunks(1) {
            events.extend(parser.feed(byte).unwrap());
        }
        if let Some(last) = parser.finish().unwrap() {
            events.push(last);
        }

        assert_eq!(events.len(), 2);
        assert_eq!(events[0].event.as_deref(), Some("delta"));
        assert_eq!(events[0].data, "你好\n世界");
        assert_eq!(events[1].event, None);
        assert_eq!(events[1].data, "tail-without-newline");
    }

    #[tokio::test]
    async fn check_http_status_parses_retry_after_and_json_error() {
        let mut server = mockito::Server::new_async().await;
        let endpoint = server
            .mock("POST", "/err")
            .with_status(429)
            .with_header("retry-after", "3")
            .with_header("content-type", "application/json")
            .with_body(r#"{"error":{"message":"slow down"}}"#)
            .create_async()
            .await;

        let resp = build_http_client()
            .unwrap()
            .post(format!("{}/err", server.url()))
            .send()
            .await
            .unwrap();
        let err = check_http_status(resp).await.unwrap_err();
        endpoint.assert_async().await;
        assert_eq!(
            err,
            ModelError::Http {
                status: 429,
                message: "slow down".into(),
                retry_after_ms: Some(3_000),
            }
        );
        assert!(err.is_transient());
    }

    #[test]
    fn resolve_image_validates_data_urls_and_encodes_files() {
        assert!(resolve_image_base64(&ImageSource::DataUrl {
            data_url: "data:image/png,plain".into(),
        })
        .is_err());

        let (mime, data) = resolve_image_base64(&ImageSource::DataUrl {
            data_url: "data:image/jpeg;base64,Zm9v".into(),
        })
        .unwrap();
        assert_eq!((mime.as_str(), data.as_str()), ("image/jpeg", "Zm9v"));

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dot.png");
        std::fs::write(&path, b"pngbytes").unwrap();
        let (mime, b64) = resolve_image_base64(&ImageSource::LocalPath {
            path: path.to_string_lossy().into_owned(),
        })
        .unwrap();
        assert_eq!(mime, "image/png");
        assert_eq!(
            base64::engine::general_purpose::STANDARD.decode(&b64).unwrap(),
            b"pngbytes"
        );
    }
}

//! One connection to an app-server: a JSON line each way per message. A task
//! of its own reads what Codex writes and decodes each line into `Incoming`,
//! in order, so no `select!` ever cuts a line in two; the client writes its
//! requests, numbered by itself, and its answers.
use super::protocol::{self, Call, Incoming, RequestId, RpcError};
use anyhow::{bail, Context, Result};
use futures::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt};
use serde::Serialize;
use serde_json::Value;
use std::time::Duration;
use tokio::sync::mpsc;

/// The longest line read or written. A completed item may carry a command's
/// whole output, so this is well above what a turn's messages usually take.
const LINE_LIMIT: usize = 16 * 1024 * 1024;
/// How long one write may take before the connection counts as gone.
const WRITE_LIMIT: Duration = Duration::from_secs(15);

pub(super) struct Wire {
    writer: Box<dyn AsyncWrite + Send + Unpin>,
    lines: mpsc::Receiver<Result<Incoming>>,
    reader: tokio::task::JoinHandle<()>,
    last_id: i64,
}

impl Wire {
    /// Starts reading `stdout`; the client writes to `stdin`.
    pub(super) fn new(stdin: Box<dyn AsyncWrite + Send + Unpin>, stdout: Box<dyn AsyncRead + Send + Unpin>) -> Self {
        let (sink, lines) = mpsc::channel(256);
        let reader = tokio::spawn(read(stdout, sink));
        Self { writer: stdin, lines, reader, last_id: 0 }
    }

    /// The next message Codex wrote. Fails once the connection ended or on a
    /// line that is no message at all.
    pub(super) async fn next(&mut self) -> Result<Incoming> {
        match self.lines.recv().await {
            Some(line) => line,
            None => bail!("Codex closed the connection"),
        }
    }

    /// Sends `call` as a new request; its id, which Codex's response names.
    pub(super) async fn request<C: Call>(&mut self, call: &C) -> Result<RequestId> {
        self.last_id += 1;
        self.write(&protocol::request(self.last_id, call)?).await?;
        Ok(RequestId::Number(self.last_id))
    }

    /// Ends the handshake, once `initialize` was answered.
    pub(super) async fn initialized(&mut self) -> Result<()> {
        self.write(&protocol::initialized()).await
    }

    /// Answers Codex's request `id` with `result`.
    pub(super) async fn answer<T: Serialize>(&mut self, id: &RequestId, result: &T) -> Result<()> {
        self.write(&protocol::answer(id, result)).await
    }

    /// Refuses Codex's request `id`.
    pub(super) async fn refuse(&mut self, id: &RequestId, error: &RpcError) -> Result<()> {
        self.write(&protocol::refuse(id, error)).await
    }

    async fn write(&mut self, line: &Value) -> Result<()> {
        let mut frame = serde_json::to_vec(line)?;
        anyhow::ensure!(frame.len() <= LINE_LIMIT, "a message to Codex exceeds {LINE_LIMIT} bytes");
        frame.push(b'\n');
        let written = async {
            self.writer.write_all(&frame).await?;
            self.writer.flush().await
        };
        tokio::time::timeout(WRITE_LIMIT, written)
            .await
            .context("Codex took too long to read what the client wrote")?
            .context("cannot write to Codex")
    }
}

impl Drop for Wire {
    fn drop(&mut self) {
        self.reader.abort();
    }
}

/// Reads `stdout` line by line into `sink` until it ends, a line cannot be
/// read, or nobody listens.
async fn read(stdout: Box<dyn AsyncRead + Send + Unpin>, sink: mpsc::Sender<Result<Incoming>>) {
    let mut stdout = futures::io::BufReader::new(stdout);
    let mut line = Vec::new();
    loop {
        line.clear();
        let read = read_line(&mut stdout, &mut line).await;
        let decoded = match read {
            Ok(false) => return,
            Ok(true) if line.iter().all(u8::is_ascii_whitespace) => continue,
            Ok(true) => serde_json::from_slice(&line).context("Codex wrote a line that is not JSON").and_then(Incoming::decode),
            Err(error) => Err(error),
        };
        let failed = decoded.is_err();
        if sink.send(decoded).await.is_err() || failed {
            return;
        }
    }
}

/// Reads one line into `line`, without its end; false at the end of input.
async fn read_line(stdout: &mut (impl AsyncBufReadExt + Unpin), line: &mut Vec<u8>) -> Result<bool> {
    loop {
        let buffered = stdout.fill_buf().await.context("cannot read from Codex")?;
        if buffered.is_empty() {
            anyhow::ensure!(line.is_empty(), "Codex ended its output in the middle of a line");
            return Ok(false);
        }
        let end = buffered.iter().position(|&byte| byte == b'\n');
        let taken = end.map_or(buffered.len(), |at| at + 1);
        anyhow::ensure!(line.len() + taken <= LINE_LIMIT + 1, "Codex wrote a line over {LINE_LIMIT} bytes");
        line.extend_from_slice(&buffered[..end.unwrap_or(taken)]);
        stdout.consume_unpin(taken);
        if end.is_some() {
            return Ok(true);
        }
    }
}

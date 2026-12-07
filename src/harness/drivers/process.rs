//! One owned stdio connection per attempt. The transport does not inherit the
//! daemon environment, and EOF/exit are never interpreted as a turn result.
use anyhow::{ensure, Context, Result};
use serde_json::Value;
use std::{path::Path, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, ChildStdout, Command},
    time::{timeout, timeout_at, Instant},
};

pub(super) const SETUP_TIMEOUT: Duration = Duration::from_secs(15);
const FRAME_LIMIT: usize = 4 * 1024 * 1024;

pub(super) fn command(program: &Path, cwd: &Path) -> Command {
    let mut cmd = Command::new(program);
    cmd.env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("LANG", "en_US.UTF-8")
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .process_group(0);
    cmd
}

pub(super) async fn output(mut command: Command, limit: usize) -> Result<Vec<u8>> {
    let mut child = command.spawn().context("cannot start local executable")?;
    let mut stdout = child
        .stdout
        .take()
        .context("missing process output")?
        .take(limit as u64 + 1);
    let mut result = Vec::new();
    let read = timeout(SETUP_TIMEOUT, async {
        stdout.read_to_end(&mut result).await?;
        ensure!(result.len() <= limit, "local command exceeds output limit");
        ensure!(child.wait().await?.success(), "local command failed");
        Ok(())
    })
    .await;
    if !matches!(read, Ok(Ok(()))) {
        kill_group(&child);
        let _ = child.kill().await;
    }
    read.context("local command timed out")??;
    Ok(result)
}

fn kill_group(child: &Child) {
    if let Some(id) = child.id() {
        let _ = nix::sys::signal::killpg(
            nix::unistd::Pid::from_raw(id as i32),
            nix::sys::signal::Signal::SIGKILL,
        );
    }
}

pub(super) struct Connection {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    partial: Vec<u8>,
}

impl Connection {
    pub(super) fn spawn(mut command: Command) -> Result<Self> {
        let mut child = command
            .stdin(Stdio::piped())
            .spawn()
            .context("cannot start harness process")?;
        Ok(Self {
            stdin: child.stdin.take(),
            stdout: BufReader::new(child.stdout.take().context("missing harness stdout")?),
            child,
            partial: Vec::new(),
        })
    }
    pub(super) async fn send(&mut self, message: &Value) -> Result<()> {
        let mut frame = serde_json::to_vec(message)?;
        ensure!(frame.len() <= FRAME_LIMIT, "harness frame too large");
        frame.push(b'\n');
        let stream = self.stdin.as_mut().context("harness is closed")?;
        timeout(SETUP_TIMEOUT, stream.write_all(&frame))
            .await
            .context("harness send timed out")??;
        Ok(())
    }
    // Keep a partial line across cancellation of recv() in tokio::select!.
    pub(super) async fn recv(&mut self) -> Result<Value> {
        loop {
            let bytes = self.stdout.fill_buf().await?;
            ensure!(!bytes.is_empty(), "harness connection closed");
            let end = bytes.iter().position(|&b| b == b'\n');
            let used = end.map_or(bytes.len(), |at| at + 1);
            ensure!(
                self.partial.len() + used <= FRAME_LIMIT,
                "oversized harness event"
            );
            self.partial.extend_from_slice(&bytes[..used]);
            self.stdout.consume(used);
            if end.is_some() {
                let message =
                    serde_json::from_slice(&self.partial).context("invalid harness event")?;
                self.partial.clear();
                return Ok(message);
            }
        }
    }

    pub(super) async fn recv_until(
        &mut self,
        deadline: Option<Instant>,
        timeout_msg: &'static str,
    ) -> Result<Value> {
        match deadline {
            Some(at) => timeout_at(at, self.recv()).await.context(timeout_msg)?,
            None => self.recv().await,
        }
    }

    pub(super) async fn close(&mut self) {
        self.stdin.take();
        // Leave the leader unreaped until after group cleanup. It may have
        // exited before a helper inherited from the SDK. Its PID cannot be
        // recycled while still owned here.
        let _ = timeout(Duration::from_secs(2), async {
            loop {
                let bytes = self.stdout.fill_buf().await?;
                if bytes.is_empty() {
                    return std::io::Result::Ok(());
                }
                let used = bytes.len();
                self.stdout.consume(used);
            }
        })
        .await;
        kill_group(&self.child);
        let _ = self.child.start_kill();
        let _ = self.child.wait().await;
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        kill_group(&self.child);
    }
}

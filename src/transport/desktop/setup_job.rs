//! The setup window owns its connection/login job, including cancellation and
//! process reaping. Dropping the window cannot detach an authentication process.
use std::{future::Future, thread::JoinHandle, time::Duration};
use tokio_util::sync::CancellationToken;
pub(super) struct SetupJob {
    stop: CancellationToken,
    thread: Option<JoinHandle<()>>,
}
impl SetupJob {
    pub fn start<T: Send + 'static, F: Future<Output = anyhow::Result<T>> + Send + 'static>(
        job: impl FnOnce(CancellationToken) -> F + Send + 'static,
    ) -> anyhow::Result<(Self, tokio::sync::oneshot::Receiver<anyhow::Result<T>>)> {
        let stop = CancellationToken::new();
        let token = stop.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let thread = std::thread::Builder::new()
            .name("miumiu-setup".into())
            .spawn(move || {
                let result = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => {
                        let result = runtime.block_on(job(token));
                        runtime.shutdown_timeout(Duration::from_secs(2));
                        result
                    }
                    Err(error) => Err(error.into()),
                };
                let _ = tx.send(result);
            })?;
        Ok((
            Self {
                stop,
                thread: Some(thread),
            },
            rx,
        ))
    }
}
impl Drop for SetupJob {
    fn drop(&mut self) {
        self.stop.cancel();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

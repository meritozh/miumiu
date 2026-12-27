use super::{Error, Result};
use tokio_util::{sync::CancellationToken, task::TaskTracker};

/// The kernel holds the only root drop guard. Neither an actor nor a
/// subscription can keep the daemon alive after its owner leaves.
#[derive(Clone, Default)]
pub(super) struct Supervisor {
    pub root: CancellationToken,
    pub tasks: TaskTracker,
}

impl Supervisor {
    pub fn running(&self) -> Result<()> {
        if self.root.is_cancelled() {
            return Err(Error::Stopped);
        }
        Ok(())
    }

    pub async fn shutdown(&self) {
        self.root.cancel();
        self.tasks.close();
        self.tasks.wait().await;
    }
}

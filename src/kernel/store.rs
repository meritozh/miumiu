use super::{ports::Store, supervisor::Supervisor, Error, Result};
use mmdb::ReadView;
use std::sync::Weak;

/// A dormant watch never pins MMDB's lease. Blocking reads are supervised
/// and drop their snapshot before returning a page to async code.
#[derive(Clone)]
pub(super) struct Reader {
    pub store: Weak<dyn Store>,
    pub supervisor: Supervisor,
}

impl Reader {
    pub async fn read<T: Send + 'static>(
        &self,
        read: impl FnOnce(&ReadView) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        self.supervisor.running()?;
        let store = self.store.clone();
        let supervisor = self.supervisor.clone();
        self.supervisor
            .tasks
            .spawn_blocking(move || {
                supervisor.running()?;
                let store = store.upgrade().ok_or(Error::Stopped)?;
                let result = read(&store.snapshot());
                if matches!(result, Err(Error::Store(_))) {
                    supervisor.root.cancel();
                }
                result
            })
            .await?
    }
}

use super::*;
use plugin_context::read::ExecuteContextRead;
pub(super) use plugin_context::read::{text_page, ContextTextPage};
pub use plugin_context::read::{ContextReadRequest, ContextSourcePage};
impl ContextCoordinator {
    /// A terminal page starts and ends on complete UTF-8 characters. Byte reads
    /// remain unchanged for binary clients and exact reconstruction.
    pub(crate) async fn read_source_text(
        &self,
        session: &str,
        sequence: u64,
        offset: u64,
        limit: usize,
    ) -> anyhow::Result<ContextTextPage> {
        anyhow::ensure!(
            (4..=65536).contains(&limit),
            "text page limit must be 4..=65536 bytes"
        );
        let from = offset.saturating_sub(3);
        let source = self.read_source(session, sequence, from, limit + 6).await?;
        Ok(text_page(source.page, from, offset, limit)?)
    }

    pub async fn read_source(
        &self,
        session: &str,
        sequence: u64,
        offset: u64,
        limit: usize,
    ) -> anyhow::Result<ContextSourcePage> {
        let session = session.to_owned();
        self.call(self.access(None, Actor::System), move |store| {
            plugin_context::read::source_at(store, &session, sequence, offset, limit)
        })
        .await
    }

    pub async fn read_context(&self, request: ContextReadRequest) -> anyhow::Result<Value> {
        self.call(self.access(None, Actor::System), move |store| {
            request.execute(store)
        })
        .await
    }
}

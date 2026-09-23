//! Window compaction control lease.
//!
//! The bounded working-window flow in plugin-context drives one model call to
//! checkpoint a long run, then polls the streamed response under the run
//! deadline and records token usage. It must not name the root agent loop, so
//! this object-safe trait is implemented by the root `AgentRunControl` and
//! consumed generically by plugin-context.

use std::future::Future;

use async_trait::async_trait;

use miumiu_contracts::llm::TokenUsage;

/// Cooperative control surface for the checkpoint/compaction window flow.
#[async_trait]
pub trait WindowRunControl: Send + Sync {
    /// Check a model boundary without consuming an iteration. Returns the
    /// 1-based iteration number on success, or an error on a controlled stop.
    fn before_completion(&self, aborted: bool) -> anyhow::Result<usize>;
    /// Report the current controlled stop without consuming an iteration.
    fn external_stop(&self, aborted: bool) -> Option<anyhow::Error>;
    /// Record model token usage against the running budget.
    fn record_usage(&self, usage: TokenUsage);
    /// Await `fut` under the run deadline; a deadline hit becomes the same
    /// controlled-stop error as `external_stop(..)`.
    async fn await_deadline<F>(&self, fut: F) -> anyhow::Result<F::Output>
    where
        F: Future + Send,
        F::Output: Send;
}

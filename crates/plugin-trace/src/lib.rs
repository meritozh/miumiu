//! The process owns the tracing subscriber. These functions emit to it from
//! the actual model call and settled dispatch, carrying no message contents.
pub fn model_run_span(
    provider_id: &str,
    model_id: &str,
    run_id: Option<&str>,
    session_id: Option<&str>,
) -> tracing::Span {
    tracing::info_span!("model.run", provider_id, model_id, run_id, session_id)
}

pub use miumiu_contracts::log::DispatchOutcome;
pub fn model_iteration(outcome: DispatchOutcome<'_>) {
    let cache_status = match outcome.cached_input_tokens {
        Some(0) => "miss",
        Some(_) => "hit",
        None => "not_reported",
    };
    tracing::info!(target:"miumiu::model", iteration=outcome.iteration, status=outcome.status,
        ttft_ms=outcome.ttft_ms, latency_ms=outcome.latency_ms, input_tokens=outcome.input_tokens,
        output_tokens=outcome.output_tokens, cached_input_tokens=outcome.cached_input_tokens,
        cache_status, shadow_delta_tokens=outcome.shadow_delta_tokens, "model dispatch settled");
}

pub struct TracingSink;
impl miumiu_contracts::log::DispatchTrace for TracingSink {
    fn model_iteration(&self, outcome: DispatchOutcome<'_>) {
        model_iteration(outcome);
    }
}
pub struct TracePlugin;
#[async_trait::async_trait]
impl nucleus_core::Plugin for TracePlugin {
    fn name(&self) -> &str {
        "miumiu.dispatch-trace"
    }
    async fn apply(&self, ctx: nucleus_core::Context) -> nucleus_core::Result<()> {
        ctx.provide_key(
            miumiu_contracts::log::TRACE,
            std::sync::Arc::new(TracingSink),
        )
        .await
    }
}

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

pub struct DispatchOutcome<'a> {
    pub iteration: u64,
    pub status: &'a str,
    pub ttft_ms: Option<u64>,
    pub latency_ms: Option<u64>,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    /// Absent when the provider omitted cache information, including errors.
    pub cached_input_tokens: Option<u64>,
    pub shadow_delta_tokens: Option<i64>,
}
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

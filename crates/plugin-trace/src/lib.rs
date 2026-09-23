//! Structured-tracing field conventions for MiuMiu.
//!
//! Every runtime span that is logically scoped to a chat session, a single
//! run, or a feature-scope activation MUST record these fields under the
//! exact names defined here. Centralizing the names lets downstream layers
//! (the log router in `plugin-log`, the daemon's trace viewer, and any
//! future OpenTelemetry exporter) aggregate by these dimensions without
//! stringly-typed drift.
//!
//! The global `tracing` subscriber is installed once in `src/main.rs`; this
//! crate does not install a layer. It only owns:
//!
//! * the canonical field-name constants ([`FIELD_SESSION_ID`],
//!   [`FIELD_RUN_ID`], [`FIELD_FEATURE_SCOPE_ID`]),
//! * thin helpers ([`session_span`], [`run_span`], [`feature_scope_span`])
//!   that build `tracing::Span`s with the right fields pre-populated,
//! * the nucleus [`TracePlugin`] (currently a no-op marker; reserved for a
//!   future trace layer that joins spans across these dimensions).

use nucleus_core::{Context, Plugin};

/// Span field: which chat session a span belongs to.
pub const FIELD_SESSION_ID: &str = "session_id";
/// Span field: which durable run a span belongs to.
pub const FIELD_RUN_ID: &str = "run_id";
/// Span field: which feature-scope activation a span belongs to.
pub const FIELD_FEATURE_SCOPE_ID: &str = "feature_scope_id";

/// Build a [`tracing::Span`] at the default `info` level annotated with the
/// session id. Use as the parent span for any per-session work.
///
/// The span's static name is `"session"`; to give the span a custom name,
/// callers can use `tracing::span!` directly with the same field literals.
pub fn session_span(session_id: &str) -> tracing::Span {
    tracing::span!(tracing::Level::INFO, "session", session_id = session_id)
}

/// Build a [`tracing::Span`] at the default `info` level annotated with the
/// run id. Use as the parent span for any per-run work.
pub fn run_span(run_id: &str) -> tracing::Span {
    tracing::span!(tracing::Level::INFO, "run", run_id = run_id)
}

/// Build a [`tracing::Span`] at the default `info` level annotated with the
/// feature-scope id. Use as the parent span for any per-feature-scope work.
pub fn feature_scope_span(feature_scope_id: &str) -> tracing::Span {
    tracing::span!(
        tracing::Level::INFO,
        "feature_scope",
        feature_scope_id = feature_scope_id
    )
}

/// Build a metadata-only span for one shadow-planner iteration.
///
/// The span records only low-cardinality metadata: the iteration number, run
/// id, model/provider ids, the cache-status enum token (NEVER collapsed to a
/// bool — `Unavailable` stays the string `"unavailable"`), prefix
/// availability enum tokens, TTFT/latency, this dispatch's token counts, and
/// the optional shadow token delta. It deliberately NEVER carries prompt
/// bodies, tool results, `Authorization` material, or `provider_raw` (which may
/// embed provider wire detail) — only the enumerated/count values below are
/// attached.
#[allow(clippy::too_many_arguments)]
pub fn shadow_iteration_span(
    iteration: u32,
    run_id: &str,
    model_id: &str,
    provider_id: &str,
    cache_status: &str,
    prefix_availability: &str,
    candidate_prefix: &str,
    ttft_ms: Option<u64>,
    total_latency_ms: Option<u64>,
    input_tokens: u64,
    output_tokens: u64,
    cached_input_tokens: Option<u64>,
    reasoning_tokens: Option<u64>,
    shadow_token_delta: Option<i64>,
) -> tracing::Span {
    tracing::span!(
        tracing::Level::INFO,
        "shadow_planner.iteration",
        iteration = iteration,
        run_id = run_id,
        model_id = model_id,
        provider_id = provider_id,
        cache_status = cache_status,
        prefix_availability = prefix_availability,
        candidate_prefix = candidate_prefix,
        ttft_ms = ttft_ms,
        total_latency_ms = total_latency_ms,
        input_tokens = input_tokens,
        output_tokens = output_tokens,
        cached_input_tokens = cached_input_tokens,
        reasoning_tokens = reasoning_tokens,
        shadow_token_delta = shadow_token_delta,
    )
}

/// Marker nucleus plugin that reserves the `miumiu.trace` slot.
///
/// Phase 5: installs nothing yet. A later phase will register a trace layer
/// here that indexes spans by [`FIELD_SESSION_ID`] / [`FIELD_RUN_ID`] /
/// [`FIELD_FEATURE_SCOPE_ID`] for the daemon's trace viewer.
pub struct TracePlugin;

#[async_trait::async_trait]
impl Plugin for TracePlugin {
    fn name(&self) -> &str {
        "miumiu.trace"
    }

    async fn apply(&self, _ctx: Context) -> nucleus_core::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn field_names_are_stable() {
        // These strings are matched by downstream layers; do not rename
        // without a migration plan.
        assert_eq!(FIELD_SESSION_ID, "session_id");
        assert_eq!(FIELD_RUN_ID, "run_id");
        assert_eq!(FIELD_FEATURE_SCOPE_ID, "feature_scope_id");
    }

    #[test]
    fn spans_can_be_built_without_panicking() {
        let _s = session_span("sess-1");
        let _r = run_span("run-1");
        let _f = feature_scope_span("fs-1");
    }

    #[test]
    fn shadow_iteration_span_builds_with_metadata_only() {
        // Building must not panic; fields are metadata-only. Field VALUES are
        // asserted by the real-subscriber capture test below.
        let _span = shadow_iteration_span(
            7,
            "run-1",
            "gpt-x",
            "openai",
            "hit",
            "stable",
            "stable",
            Some(12),
            Some(123),
            100,
            50,
            Some(20),
            Some(5),
            Some(4),
        );
    }

    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};
    use tracing::span::{Attributes, Id};
    use tracing::subscriber::Subscriber;
    use tracing_subscriber::layer::{Context, Layer, SubscriberExt};
    use tracing_subscriber::registry::LookupSpan;

    /// A layer that records every new span's fields as stringified k=v pairs.
    #[derive(Default, Clone)]
    struct Capture {
        spans: Arc<Mutex<Vec<HashMap<String, String>>>>,
    }

    struct Rec<'a> {
        map: &'a mut HashMap<String, String>,
    }

    impl tracing::field::Visit for Rec<'_> {
        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            self.map
                .insert(field.name().to_string(), format!("{value:?}"));
        }
    }

    impl<S: Subscriber> Layer<S> for Capture
    where
        S: for<'a> LookupSpan<'a>,
    {
        fn on_new_span(&self, attrs: &Attributes<'_>, _id: &Id, _ctx: Context<'_, S>) {
            let mut map = HashMap::new();
            attrs.record(&mut Rec { map: &mut map });
            self.spans.lock().unwrap().push(map);
        }
    }

    /// Item 5.2: capture the shadow span through a REAL tracing subscriber and
    /// assert the metadata fields are attached — crucially `cache_status` and
    /// `prefix_availability` keep their enum string ("unavailable") and are NOT
    /// collapsed to false/0.
    #[test]
    fn shadow_span_fields_are_captured_by_real_subscriber() {
        let capture = Capture::default();
        let handle = capture.clone();
        let subscriber = tracing_subscriber::registry().with(capture);
        let _guard = tracing::subscriber::set_default(subscriber);

        // "unavailable" must survive as the literal string, not bool/0.
        let span = shadow_iteration_span(
            7,
            "run-cap",
            "gpt-x",
            "openai",
            "unavailable",
            "unavailable",
            "unavailable",
            Some(12),
            Some(123),
            100,
            50,
            None,
            None,
            None,
        );
        let _entered = span.enter();

        let spans = handle.spans.lock().unwrap();
        assert_eq!(spans.len(), 1, "exactly one span created");
        let f = &spans[0];
        // Required metadata fields present.
        for required in [
            "model_id",
            "provider_id",
            "cache_status",
            "prefix_availability",
            "candidate_prefix",
            "ttft_ms",
            "total_latency_ms",
            "input_tokens",
            "output_tokens",
            "iteration",
            "run_id",
        ] {
            assert!(f.contains_key(required), "missing span field {required}");
        }
        assert_eq!(f.get("model_id").map(String::as_str), Some("\"gpt-x\""));
        // Unavailable stays the enum string, never a bool or 0.
        assert_eq!(
            f.get("cache_status").map(String::as_str),
            Some("\"unavailable\""),
            "cache_status must keep the enum string, not collapse to bool/0"
        );
        assert_eq!(
            f.get("prefix_availability").map(String::as_str),
            Some("\"unavailable\""),
        );
        // tracing unwraps Option<u64> and records the scalar.
        assert_eq!(f.get("ttft_ms").map(String::as_str), Some("12"));
        assert_eq!(f.get("total_latency_ms").map(String::as_str), Some("123"));
        // None-valued fields are absent (never a fabricated 0).
        assert!(
            !f.contains_key("cached_input_tokens")
                || f.get("cached_input_tokens").map(String::as_str) == Some("None")
        );
        assert!(
            !f.contains_key("shadow_token_delta")
                || f.get("shadow_token_delta").map(String::as_str) == Some("None")
        );
    }
}

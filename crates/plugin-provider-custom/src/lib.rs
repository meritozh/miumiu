//! Custom OpenAI-compatible provider speaking the **Responses API**
//! (`POST {base_url}/responses`), not Chat Completions.
//!
//! rig-core 0.37 ships a native [`ResponsesCompletionModel`]; this crate only
//! wires the client (base URL, session header, credential injection) and
//! forwards to the shared single-shot [`run_chat`] and multi-turn
//! [`run_agent_with_model`] drivers from `plugin-llm`.
//!
//! # Security
//!
//! The bearer API key arrives as an already-resolved `&str` (the registry
//! pulls it from `MIUMIU_CUSTOM_API_KEY` / `SUPER_RELAY_API_KEY` env or config)
//! and is handed to rig's builder, which places it in the `Authorization`
//! header. It is never written to disk, never included in an error message,
//! and never echoed back. `x-session-id` is now an explicit, user-configurable
//! value (provider config `sessionId` or `MIUMIU_CUSTOM_SESSION_ID`); when
//! unset the header is omitted entirely — no production test default.

use anyhow::Result;
use reqwest::header::{HeaderMap, HeaderValue};
use rig_core::providers::openai;
use rig_core::providers::openai::responses_api::ResponsesCompletionModel;

use miumiu_contracts::llm::{AssistantMessage, ChatRequest, ProviderId};
use plugin_llm::agent_loop::{run_agent_with_model, AgentRunOutput, AgentRunParams};
use plugin_llm::convert::chat_request_to_rig;
use plugin_llm::helpers::run_chat;
use plugin_llm::{LlmAdapter, RoutedModel};

/// Default relay base URL. rig appends `/responses`, so the wire endpoint is
/// `https://super-relay.byted.org/v1/responses` exactly once.
const DEFAULT_BASE_URL: &str = "https://super-relay.byted.org/v1";

/// Environment fallback for the `x-session-id` header when the provider config
/// does not set `sessionId`. Production never injects a fixed test value.
const SESSION_ID_ENV: &str = "MIUMIU_CUSTOM_SESSION_ID";

/// Resolve the `x-session-id` header value: explicit provider config wins,
/// then the environment fallback. Empty/None means the header is omitted —
/// there is deliberately no production default test value.
fn resolve_session_id(routed: &RoutedModel<'_>) -> Option<String> {
    let from_config = routed
        .provider
        .session_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    if from_config.is_some() {
        return from_config;
    }
    std::env::var(SESSION_ID_ENV)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn build_model(routed: &RoutedModel<'_>, api_key: &str) -> Result<ResponsesCompletionModel> {
    let base = routed
        .provider
        .base_url
        .as_deref()
        .filter(|value| !value.is_empty())
        .unwrap_or(DEFAULT_BASE_URL);

    let mut headers = HeaderMap::new();
    if let Some(session_id) = resolve_session_id(routed) {
        let value = HeaderValue::from_str(&session_id)
            .map_err(|error| anyhow::anyhow!("invalid x-session-id value: {error}"))?;
        headers.insert("x-session-id", value);
    }

    // `api_key` becomes the `Authorization: Bearer …` header inside rig's
    // builder; it is intentionally not traced or included in any error path.
    let client = openai::Client::builder()
        .api_key(api_key)
        .base_url(base)
        .http_headers(headers)
        .build()
        .map_err(|error| anyhow::anyhow!("failed to build custom Responses API client: {error}"))?;

    Ok(ResponsesCompletionModel::new(
        client,
        routed.route.model.clone(),
    ))
}

pub async fn chat(
    routed: &RoutedModel<'_>,
    api_key: &str,
    req: ChatRequest,
) -> Result<AssistantMessage> {
    let model = build_model(routed, api_key)?;
    let rig_req = chat_request_to_rig(&req, &routed.route.model)?;
    run_chat(model, rig_req, routed.model.info.limit.output).await
}

pub async fn run_agent(
    routed: &RoutedModel<'_>,
    api_key: &str,
    params: AgentRunParams,
) -> Result<AgentRunOutput> {
    let model = build_model(routed, api_key)?;
    run_agent_with_model(model, params).await
}

pub struct CustomAdapter;

#[async_trait::async_trait]
impl LlmAdapter for CustomAdapter {
    fn provider(&self) -> ProviderId {
        ProviderId::Custom
    }

    async fn chat(
        &self,
        routed: &RoutedModel<'_>,
        api_key: &str,
        request: ChatRequest,
    ) -> Result<AssistantMessage> {
        chat(routed, api_key, request).await
    }

    async fn run_agent(
        &self,
        routed: &RoutedModel<'_>,
        api_key: &str,
        params: AgentRunParams,
    ) -> Result<AgentRunOutput> {
        run_agent(routed, api_key, params).await
    }
}

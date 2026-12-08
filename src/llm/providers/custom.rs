//! Custom OpenAI-compatible provider speaking the **Responses API**
//! (`POST {base_url}/responses`).

use anyhow::Result;
use miumiu_contracts::llm::ProviderId;
use miumiu_contracts::model::{ProviderModel, RoutedModel};
use reqwest::header::{HeaderMap, HeaderValue};
use rig_core::providers::openai;
use rig_core::providers::openai::responses_api::ResponsesCompletionModel;

const SESSION_ID_ENV: &str = "MIUMIU_CUSTOM_SESSION_ID";

fn resolve_session_id(routed: &RoutedModel) -> Option<String> {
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

fn build_model(routed: &RoutedModel, api_key: &str) -> Result<ResponsesCompletionModel> {
    let base = routed
        .provider
        .base_url
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| anyhow::anyhow!("Custom Responses requires llm.providers.custom.baseUrl"))?;

    let mut headers = HeaderMap::new();
    if let Some(session_id) = resolve_session_id(routed) {
        let value = HeaderValue::from_str(&session_id)
            .map_err(|error| anyhow::anyhow!("invalid x-session-id value: {error}"))?;
        headers.insert("x-session-id", value);
    }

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

pub struct CustomAdapter;
impl ProviderModel for CustomAdapter {
    type Model = ResponsesCompletionModel;
    const ID: ProviderId = ProviderId::Custom;
    fn model(&self, route: &RoutedModel, key: &str) -> Result<Self::Model> {
        build_model(route, key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::providers::helpers::observed_usage;
    use crate::llm::registry::Registry;
    use futures::StreamExt;
    use miumiu_contracts::llm::{LlmConfig, TaskType};
    use rig_core::completion::{CompletionModel, GetTokenUsage};
    use serde_json::json;

    #[tokio::test]
    async fn responses_stream_reports_cache_details_over_http() {
        let mut server = mockito::Server::new_async().await;
        let config: LlmConfig = serde_json::from_value(json!({
            "providers": {"custom": {
                "apiKey": "mock-credential", "sessionId": "isolated-test",
                "baseUrl": format!("{}/v1", server.url())
            }},
            "routing": { "chat": { "provider": "openai-responses", "model": "ark/seed-evolving" } }
        }))
        .unwrap();
        let catalog =
            serde_json::from_str(include_str!("../../../assets/catalog-default.json")).unwrap();
        let registry = Registry::build(catalog, &config).unwrap();
        let route = registry.resolve_route(TaskType::Chat).unwrap();
        let key = route.provider.api_key.as_ref().unwrap().expose();
        let model = CustomAdapter.model(&route, key).unwrap();

        for cached in [None, Some(0), Some(3)] {
            let mut usage = json!({"input_tokens":10, "output_tokens":5, "total_tokens":15,
                "output_tokens_details":{"reasoning_tokens":2}});
            if let Some(value) = cached {
                usage["input_tokens_details"] = json!({"cached_tokens":value});
            }
            let done = json!({"type":"response.completed", "sequence_number":1, "response":{
                "id":"resp_1","object":"response","created_at":0,"status":"completed",
                "model":"ark/seed-evolving","output":[],"usage":usage
            }});
            let delta = json!({"output_index":0,"type":"response.output_text.delta","content_index":0,"sequence_number":0,"delta":"hello"});
            let endpoint = server
                .mock("POST", "/v1/responses")
                .match_header("authorization", "Bearer mock-credential")
                .match_header("x-session-id", "isolated-test")
                .match_body(mockito::Matcher::PartialJson(
                    json!({"model":"ark/seed-evolving","stream":true}),
                ))
                .with_header("content-type", "text/event-stream")
                .with_body(format!("data: {delta}\n\ndata: {done}\n\n"))
                .expect(1)
                .create_async()
                .await;
            let mut response = model.completion_request("hello").stream().await.unwrap();
            while let Some(item) = response.next().await {
                item.unwrap();
            }
            let raw = response.response.unwrap();
            let observed = observed_usage(&raw, raw.token_usage()).unwrap();
            assert_eq!(
                (
                    observed.input_tokens,
                    observed.output_tokens,
                    observed.total_tokens
                ),
                (10, 5, 15)
            );
            assert_eq!(observed.reasoning_tokens, Some(2));
            assert_eq!(observed.cached_input_tokens, cached);
            endpoint.assert_async().await;
        }
    }

    #[test]
    fn custom_fallback_needs_an_explicit_destination() {
        let config: LlmConfig = serde_json::from_value(json!({
            "providers": {"custom": {"apiKey": "example"}},
            "routing": {"chat": {"provider":"openai", "model":"example",
                "fallback":{"provider":"custom","model":"ark/seed-evolving"}}}
        }))
        .unwrap();
        assert!(config
            .validate_endpoints()
            .unwrap_err()
            .contains("llm.providers.custom.baseUrl"));
    }
}

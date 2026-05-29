//! OpenAI provider wrapper. Uses rig's `CompletionsClient` (Chat Completions
//! endpoint), which is the broadest-compatibility choice — works with all
//! current OpenAI models and any OpenAI-compatible third party that exposes
//! `/v1/chat/completions`. Callers who specifically want the Responses API
//! can configure `base_url` directly or wait for phase 2's catalog.

use anyhow::Result;
use rig_core::client::CompletionClient;
use rig_core::providers::openai;
use tokio_stream::wrappers::ReceiverStream;

use crate::llm::registry::RoutedModel;
use crate::llm::providers::convert::chat_request_to_rig;
use crate::llm::providers::helpers::{run_chat, run_stream};
use crate::llm::types::{AssistantMessage, ChatRequest, StreamChunk};

fn build_client(routed: &RoutedModel<'_>, api_key: &str) -> Result<openai::CompletionsClient> {
    let mut builder = openai::CompletionsClient::builder().api_key(api_key);
    if let Some(base) = routed.provider.base_url.as_deref() {
        builder = builder.base_url(base);
    }
    builder
        .build()
        .map_err(|e| anyhow::anyhow!("failed to build OpenAI client: {e}"))
}

pub async fn chat(
    routed: &RoutedModel<'_>,
    api_key: &str,
    req: ChatRequest,
) -> Result<AssistantMessage> {
    let client = build_client(routed, api_key)?;
    let model = client.completion_model(&routed.route.model);
    let rig_req = chat_request_to_rig(&req, &routed.route.model)?;
    run_chat(model, rig_req).await
}

pub async fn stream(
    routed: &RoutedModel<'_>,
    api_key: &str,
    req: ChatRequest,
) -> Result<ReceiverStream<StreamChunk>> {
    let client = build_client(routed, api_key)?;
    let model = client.completion_model(&routed.route.model);
    let rig_req = chat_request_to_rig(&req, &routed.route.model)?;
    run_stream(model, rig_req).await
}

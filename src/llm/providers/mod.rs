//! Provider dispatch.
//!
//! Two paths per provider:
//! - `chat` — single-shot completion (MemoryDream/MemoryLawyer) via
//!   `helpers::run_chat` + `convert::chat_request_to_rig`.
//! - `run_agent` — the multi-turn agent loop via `agent_loop::run_agent_with_model`,
//!   which drives `rig::Agent` over `MiumiuTool` tools.
//!
//! Routing decisions (which provider, which model, which key) come from the
//! `Registry`; each `dispatch_*` call receives a `RoutedModel<'_>` that
//! carries the resolved provider entry, model info, and route.

pub mod agent_loop;
pub mod anthropic;
pub mod codex;
pub mod convert;
pub mod deepseek;
pub mod helpers;
pub mod openai;
pub mod openrouter;
pub mod zai;
pub mod zai_anthropic;

use anyhow::Result;

use crate::llm::providers::agent_loop::{AgentRunOutput, AgentRunParams};
use crate::llm::registry::RoutedModel;
use crate::llm::types::{AssistantMessage, ChatRequest, ProviderId};

/// Internal alias for `ProviderId` used at the dispatch boundary.
pub type ProviderKind = ProviderId;

/// Single-shot completion (no tool loop) — MemoryDream/MemoryLawyer.
pub async fn dispatch_chat(
    kind: ProviderKind,
    routed: &RoutedModel<'_>,
    api_key: &str,
    req: ChatRequest,
) -> Result<AssistantMessage> {
    match kind {
        ProviderId::Codex => codex::chat(routed, api_key, req).await,
        ProviderId::Anthropic => anthropic::chat(routed, api_key, req).await,
        ProviderId::OpenAi => openai::chat(routed, api_key, req).await,
        ProviderId::OpenRouter => openrouter::chat(routed, api_key, req).await,
        ProviderId::DeepSeek => deepseek::chat(routed, api_key, req).await,
        ProviderId::ZAi => zai::chat(routed, api_key, req).await,
        ProviderId::ZAiAnthropic => zai_anthropic::chat(routed, api_key, req).await,
    }
}

/// Multi-turn agent loop driven by rig::Agent — the main chat path.
pub async fn dispatch_run_agent(
    kind: ProviderKind,
    routed: &RoutedModel<'_>,
    api_key: &str,
    params: AgentRunParams,
) -> Result<AgentRunOutput> {
    match kind {
        ProviderId::Codex => codex::run_agent(routed, api_key, params).await,
        ProviderId::Anthropic => anthropic::run_agent(routed, api_key, params).await,
        ProviderId::OpenAi => openai::run_agent(routed, api_key, params).await,
        ProviderId::OpenRouter => openrouter::run_agent(routed, api_key, params).await,
        ProviderId::DeepSeek => deepseek::run_agent(routed, api_key, params).await,
        ProviderId::ZAi => zai::run_agent(routed, api_key, params).await,
        ProviderId::ZAiAnthropic => zai_anthropic::run_agent(routed, api_key, params).await,
    }
}

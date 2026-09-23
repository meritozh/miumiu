//! Prompt contribution runtime — extracted to `plugin-prompts` (Phase 4).
//!
//! Re-exported here so existing `crate::agent::prompt::*` paths keep working.

pub use plugin_prompts::{
    configured_system_prompt, format_standing_orders, system_prompt, PromptRegistration,
    PromptRequest, PromptRuntime, PromptSnapshot, PromptTarget, CONTEXT_PROMPT_GUIDANCE,
    DEFAULT_AGENT_SYSTEM_PROMPT, WEB_PROMPT_GUIDANCE,
};

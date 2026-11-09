//! Shared setup defaults and readiness; no UI ownership.
use crate::{
    llm::{codex, types::ProviderId},
    memory::paths::RuntimePaths,
};
use std::path::PathBuf;
/// Load the existing config as a raw JSON value, falling back to the stub if
/// the file is missing or unreadable.
pub(crate) fn load_config_value(paths: &RuntimePaths) -> serde_json::Value {
    std::fs::read_to_string(&paths.config)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_else(stub_config_json)
}

/// The stub config used when no config file exists yet. Mirrors
/// `runtime::config::stub_config_json()` but as a raw `serde_json::Value`.
pub(crate) fn stub_config_json() -> serde_json::Value {
    serde_json::json!({
        "agents": crate::runtime::config::AgentProfilesConfig::default(),
        "llm": {
            "providers": {
                "openrouter": { "apiKey": "" }
            },
            "routing": {
                "chat": {
                    "provider": "openrouter",
                    "model": "nvidia/nemotron-3-super-120b-a12b:free"
                },
                "memory_dream": {
                    "provider": "openrouter",
                    "model": "meta-llama/llama-3.1-8b-instruct:free"
                },
                "memory_lawyer": {
                    "provider": "openrouter",
                    "model": "meta-llama/llama-3.1-8b-instruct:free"
                },
                "general": {
                    "provider": "openrouter",
                    "model": "nvidia/nemotron-3-super-120b-a12b:free"
                }
            }
        },
        "mcp": { "servers": {} },
        "skills": { "roots": [] },
        "plugins": { "paths": [] },
        "workflows": { "paths": [], "tickIntervalSecs": 60 },
        "standingOrders": [],
        "daemon": {
            "port": 3141,
            "maxSessions": 50,
            "sessionIdleTimeoutSecs": 3600,
            "sessionCleanupIntervalSecs": 300
        }
    })
}

/// Returns true if the chat provider is not authenticated.
pub(crate) fn needs_setup(cfg: &serde_json::Value) -> bool {
    needs_setup_with_codex_status(cfg, codex::status().chatgpt_logged_in)
}

pub(crate) fn needs_setup_with_codex_status(
    cfg: &serde_json::Value,
    codex_chatgpt_logged_in: bool,
) -> bool {
    let chat_provider = cfg
        .pointer("/llm/routing/chat/provider")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if chat_provider == ProviderId::Codex.as_route_name() {
        return !codex_chatgpt_logged_in;
    }
    let key_path = format!("/llm/providers/{chat_provider}/apiKey");
    cfg.pointer(&key_path)
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .is_empty()
}

/// Detect the cua-driver binary. Checks the standard macOS app bundle path
/// first, then PATH.
pub(crate) fn detect_cua_driver() -> Option<PathBuf> {
    let macos_path = PathBuf::from("/Applications/CuaDriver.app/Contents/MacOS/cua-driver");
    if macos_path.exists() {
        return Some(macos_path);
    }
    // Check PATH.
    if let Ok(path) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path) {
            let candidate = dir.join("cua-driver");
            if candidate.exists() {
                return Some(candidate);
            }
        }
    }
    None
}

/// Canonical model IDs from the bundled catalog (Codex uses local cache slugs).
/// The shared setup validator checks the user's catalog and overrides before
/// these defaults can be saved.
pub(crate) fn default_model_for(provider: ProviderId) -> &'static str {
    match provider {
        ProviderId::Codex => "gpt-5.4",
        ProviderId::Custom => "ark/seed-evolving",
        ProviderId::Anthropic => "claude-sonnet-4-5",
        ProviderId::OpenAi => "gpt-4o",
        ProviderId::OpenRouter => "z-ai/glm-4.5-air:free",
        ProviderId::DeepSeek => "deepseek-chat",
        ProviderId::ZAi => "glm-4.7",
        ProviderId::ZAiAnthropic => "glm-4.7",
    }
}

pub(crate) fn config_needs_setup(paths: &RuntimePaths) -> bool {
    needs_setup(&load_config_value(paths))
        || !crate::daemon::setup::runtime_configuration_ready(paths)
}

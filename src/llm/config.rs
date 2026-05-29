//! `LlmConfig` JSON parsing and per-task routing validation.
//!
//! Per-task route resolution (config → registry) lives in
//! `crate::llm::registry::Registry::resolve_route`. This module is now just
//! a thin parser + required-task-type sanity check.

use crate::llm::types::{LlmConfig, REQUIRED_TASK_TYPES};

pub fn load_llm_config(raw: &serde_json::Value) -> anyhow::Result<LlmConfig> {
    let llm = raw
        .get("llm")
        .ok_or_else(|| anyhow::anyhow!("Config missing 'llm' section"))?;

    let config: LlmConfig = serde_json::from_value(llm.clone())?;

    for task_type in REQUIRED_TASK_TYPES {
        if !config.routing.contains_key(&task_type) {
            let name = serde_json::to_value(task_type)?
                .as_str()
                .unwrap_or("unknown")
                .to_string();
            anyhow::bail!("Config llm.routing missing required task type: '{}'", name);
        }
    }

    Ok(config)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid_raw_config() -> serde_json::Value {
        serde_json::json!({
            "llm": {
                "providers": {
                    "openrouter": { "apiKey": "sk-test" }
                },
                "routing": {
                    "chat": { "provider": "openrouter", "model": "test-model" },
                    "memory_judge": { "provider": "openrouter", "model": "judge-model" },
                    "memory_extract": { "provider": "openrouter", "model": "extract-model" },
                    "general": { "provider": "openrouter", "model": "general-model" }
                }
            }
        })
    }

    #[test]
    fn load_llm_config_parses_valid_config() {
        let config = load_llm_config(&valid_raw_config()).unwrap();
        assert_eq!(config.routing.len(), 4);
        assert!(config.providers.contains_key("openrouter"));
    }

    #[test]
    fn load_llm_config_rejects_missing_llm_section() {
        let raw = serde_json::json!({});
        let err = load_llm_config(&raw).unwrap_err();
        assert!(err.to_string().contains("missing 'llm'"));
    }

    #[test]
    fn load_llm_config_rejects_missing_task_type() {
        let mut raw = valid_raw_config();
        raw["llm"]["routing"]
            .as_object_mut()
            .unwrap()
            .remove("chat");
        let err = load_llm_config(&raw).unwrap_err();
        assert!(err.to_string().contains("chat"));
    }

    #[test]
    fn load_llm_config_handles_empty_provider_map() {
        let mut raw = valid_raw_config();
        raw["llm"]["providers"] = serde_json::json!({});
        let config = load_llm_config(&raw).unwrap();
        assert!(config.providers.is_empty());
    }

    #[test]
    fn load_llm_config_accepts_optional_provider_overrides_and_filters() {
        let raw = serde_json::json!({
            "llm": {
                "providers": {
                    "anthropic": {
                        "apiKey": "sk-x",
                        "models": {
                            "claude-sonnet-4-6": {
                                "limit": { "context": 500000 }
                            }
                        },
                        "blacklist": ["claude-opus-4-5"]
                    }
                },
                "routing": {
                    "chat": { "provider": "anthropic", "model": "claude-sonnet-4-6" },
                    "memory_judge": { "provider": "anthropic", "model": "claude-haiku-4-5" },
                    "memory_extract": { "provider": "anthropic", "model": "claude-haiku-4-5" },
                    "general": { "provider": "anthropic", "model": "claude-haiku-4-5" }
                },
                "disabled_providers": ["openai"]
            }
        });
        let config = load_llm_config(&raw).unwrap();
        let anthropic = config.providers.get("anthropic").unwrap();
        assert_eq!(anthropic.models.len(), 1);
        assert!(anthropic.models.contains_key("claude-sonnet-4-6"));
        assert_eq!(anthropic.blacklist, vec!["claude-opus-4-5"]);
        assert_eq!(config.disabled_providers.len(), 1);
    }
}

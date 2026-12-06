//! `LlmConfig` JSON parsing and per-task routing validation.
//!
//! Per-task route resolution (config → registry) lives in
//! the runtime model registry. This module is now just
//! a thin parser + required-task-type sanity check.

use miumiu_contracts::llm::{LlmConfig, REQUIRED_TASK_TYPES};

pub fn load_llm_config(raw: &serde_json::Value) -> anyhow::Result<LlmConfig> {
    let llm = raw
        .get("llm")
        .ok_or_else(|| anyhow::anyhow!("Config missing 'llm' section"))?;

    let mut config: LlmConfig = serde_json::from_value(llm.clone())?;

    for (alias, canonical) in [
        ("openai-responses", "custom"),
        ("zai_anthropic", "zai-anthropic"),
    ] {
        if let Some(value) = config.providers.remove(alias) {
            anyhow::ensure!(
                !config.providers.contains_key(canonical),
                "duplicate provider configuration for {canonical} and {alias}"
            );
            config.providers.insert(canonical.to_owned(), value);
        }
    }
    if !config.routing.is_empty() {
        for task_type in REQUIRED_TASK_TYPES {
            if !config.routing.contains_key(&task_type) {
                let name = serde_json::to_value(task_type)?
                    .as_str()
                    .unwrap_or("unknown")
                    .to_string();
                anyhow::bail!("Config llm.routing missing required task type: '{}'", name);
            }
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
                    "memory_dream": { "provider": "openrouter", "model": "dream-model" },
                    "memory_lawyer": { "provider": "openrouter", "model": "lawyer-model" },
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
    fn load_llm_config_allows_empty_routing() {
        let empty = serde_json::json!({
            "llm": {
                "providers": {},
                "routing": {}
            }
        });
        let cfg = load_llm_config(&empty).unwrap();
        assert!(cfg.routing.is_empty());

        let omitted = serde_json::json!({
            "llm": {
                "providers": {}
            }
        });
        let cfg2 = load_llm_config(&omitted).unwrap();
        assert!(cfg2.routing.is_empty());
    }

    #[test]
    fn load_llm_config_handles_empty_provider_map() {
        let mut raw = valid_raw_config();
        raw["llm"]["providers"] = serde_json::json!({});
        let config = load_llm_config(&raw).unwrap();
        assert!(config.providers.is_empty());
    }

    #[test]
    fn memory_inference_trust_defaults_to_same_chat_provider_only() {
        let config = load_llm_config(&valid_raw_config()).unwrap();
        assert!(config.memory_inference.trusted_providers.is_empty());

        let mut raw = valid_raw_config();
        raw["llm"]["memoryInference"] = serde_json::json!({
            "trustedProviders": ["anthropic"]
        });
        let config = load_llm_config(&raw).unwrap();
        assert_eq!(
            config.memory_inference.trusted_providers,
            vec![miumiu_contracts::llm::ProviderId::Anthropic]
        );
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
                    "memory_dream": { "provider": "anthropic", "model": "claude-haiku-4-5" },
                    "memory_lawyer": { "provider": "anthropic", "model": "claude-haiku-4-5" },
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

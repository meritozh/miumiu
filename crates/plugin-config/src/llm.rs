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
                "providers": { "openrouter": { "apiKey": "sk-test" } },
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
    fn load_llm_config_validates_routing_and_missing_sections() {
        let config = load_llm_config(&valid_raw_config()).unwrap();
        assert_eq!((config.routing.len(), config.providers.contains_key("openrouter"), config.memory_inference.trusted_providers.is_empty()), (4, true, true));

        assert!(load_llm_config(&serde_json::json!({})).unwrap_err().to_string().contains("missing 'llm'"));

        let mut missing_chat = valid_raw_config();
        missing_chat["llm"]["routing"].as_object_mut().unwrap().remove("chat");
        assert!(load_llm_config(&missing_chat).unwrap_err().to_string().contains("chat"));

        for raw in [serde_json::json!({ "llm": { "providers": {}, "routing": {} } }), serde_json::json!({ "llm": { "providers": {} } })] {
            assert!(load_llm_config(&raw).unwrap().routing.is_empty());
        }
    }

    #[test]
    fn load_llm_config_trust_overrides_and_filters() {
        let mut raw = valid_raw_config();
        raw["llm"]["providers"] = serde_json::json!({});
        raw["llm"]["memoryInference"] = serde_json::json!({ "trustedProviders": ["anthropic"] });
        let config = load_llm_config(&raw).unwrap();
        assert!(config.providers.is_empty());
        assert_eq!(config.memory_inference.trusted_providers, vec![miumiu_contracts::llm::ProviderId::Anthropic]);

        let raw = serde_json::json!({
            "llm": {
                "providers": { "anthropic": { "apiKey": "sk-x", "models": { "claude-sonnet-4-6": { "limit": { "context": 500000 } } }, "blacklist": ["claude-opus-4-5"] } },
                "routing": { "chat": { "provider": "anthropic", "model": "claude-sonnet-4-6" }, "memory_dream": { "provider": "anthropic", "model": "claude-haiku-4-5" }, "memory_lawyer": { "provider": "anthropic", "model": "claude-haiku-4-5" }, "general": { "provider": "anthropic", "model": "claude-haiku-4-5" } },
                "disabled_providers": ["openai"]
            }
        });
        let config = load_llm_config(&raw).unwrap();
        let anthropic = &config.providers["anthropic"];
        assert_eq!((anthropic.models.len(), anthropic.models.contains_key("claude-sonnet-4-6"), config.disabled_providers.len()), (1, true, 1));
        assert_eq!(anthropic.blacklist, vec!["claude-opus-4-5"]);
    }
}

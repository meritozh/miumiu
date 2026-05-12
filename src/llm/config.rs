use crate::llm::secret::SecretString;
use crate::llm::types::{LlmConfig, LlmProviderConfig, RouteConfig, TaskType, REQUIRED_TASK_TYPES};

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

pub struct ResolvedRoute {
    pub route: RouteConfig,
    pub provider_config: LlmProviderConfig,
}

pub fn resolve_route(config: &LlmConfig, task_type: TaskType) -> anyhow::Result<ResolvedRoute> {
    let route = config
        .routing
        .get(&task_type)
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("No route configured for task type: {:?}", task_type))?;

    let provider_config = config
        .providers
        .get(&route.provider)
        .cloned()
        .unwrap_or_default();

    Ok(ResolvedRoute {
        route,
        provider_config,
    })
}

pub fn resolve_api_key(provider_config: &LlmProviderConfig, provider: &str) -> SecretString {
    if let Some(key) = &provider_config.api_key {
        if !key.is_empty() {
            return key.clone();
        }
    }
    let env_key = format!("{}_API_KEY", provider.to_uppercase().replace('-', "_"));
    SecretString::from(std::env::var(&env_key).unwrap_or_default())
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
    fn resolve_route_returns_correct_provider() {
        let config = load_llm_config(&valid_raw_config()).unwrap();
        let resolved = resolve_route(&config, TaskType::Chat).unwrap();
        assert_eq!(resolved.route.provider, "openrouter");
        assert_eq!(resolved.route.model, "test-model");
        assert_eq!(
            resolved
                .provider_config
                .api_key
                .as_ref()
                .map(|k| k.expose()),
            Some("sk-test")
        );
    }

    #[test]
    fn resolve_route_defaults_missing_provider_config() {
        let mut raw = valid_raw_config();
        raw["llm"]["routing"]["chat"]["provider"] = serde_json::json!("unknown_provider");
        let config = load_llm_config(&raw).unwrap();
        let resolved = resolve_route(&config, TaskType::Chat).unwrap();
        assert_eq!(resolved.provider_config.api_key, None);
    }

    #[test]
    fn resolve_api_key_prefers_config_over_env() {
        let pc = LlmProviderConfig {
            api_key: Some(SecretString::from("from-config")),
            base_url: None,
        };
        assert_eq!(resolve_api_key(&pc, "openrouter").expose(), "from-config");
    }

    #[test]
    fn resolve_api_key_falls_back_to_env() {
        let pc = LlmProviderConfig {
            api_key: None,
            base_url: None,
        };
        // OPENROUTER_API_KEY is likely not set in test env; just exercise the
        // path and confirm it returns a SecretString without panicking.
        let _key = resolve_api_key(&pc, "openrouter");
    }

    #[test]
    fn load_llm_config_handles_empty_provider_map() {
        let mut raw = valid_raw_config();
        raw["llm"]["providers"] = serde_json::json!({});
        let config = load_llm_config(&raw).unwrap();
        assert!(config.providers.is_empty());
    }
}

use crate::llm::config::load_llm_config;
use crate::llm::types::REQUIRED_TASK_TYPES;
use crate::mcp::client::McpStdioConfig;
use crate::memory::paths::RuntimePaths;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("{0}")]
    Validation(String),
    #[error("invalid JSON in {path}: {reason}")]
    InvalidJson { path: String, reason: String },
    #[error("config llm: {0}")]
    LlmConfig(String),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppConfig {
    pub llm: crate::llm::types::LlmConfig,
    #[serde(default)]
    pub database: DatabaseConfig,
    /// Filesystem root that the LLM-driven file tools (`read`, `write`, `edit`,
    /// `glob`, `grep`) are allowed to touch. If unset, defaults to the process
    /// working directory at runtime startup.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_root: Option<String>,
    /// House policies controlling which tool ticket domains each agent type can
    /// request. Empty falls back to the built-in default (main agent: read,
    /// write, query, carrier).
    #[serde(default)]
    pub house: Vec<crate::house::types::HousePolicy>,
    #[serde(default)]
    pub mcp: McpConfig,
    #[serde(default)]
    pub skills: SkillsConfig,
    #[serde(default)]
    pub workflows: WorkflowsConfig,
    #[serde(default)]
    pub standing_orders: Vec<serde_json::Value>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DatabaseConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpConfig {
    #[serde(default)]
    pub servers: HashMap<String, McpStdioConfig>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillsConfig {
    #[serde(default)]
    pub roots: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowsConfig {
    #[serde(default)]
    pub paths: Vec<String>,
    #[serde(default = "default_workflow_tick_secs")]
    pub tick_interval_secs: u64,
}

impl Default for WorkflowsConfig {
    fn default() -> Self {
        Self {
            paths: Vec::new(),
            tick_interval_secs: default_workflow_tick_secs(),
        }
    }
}

fn default_workflow_tick_secs() -> u64 {
    60
}

pub fn default_house_policies() -> Vec<crate::house::types::HousePolicy> {
    vec![crate::house::types::HousePolicy {
        agent_type: "main".to_string(),
        allowed_domains: vec![
            "read".into(),
            "write".into(),
            "query".into(),
            "carrier".into(),
        ],
        max_tickets_per_turn: None,
    }]
}

#[derive(Debug)]
pub enum LoadConfigResult {
    Ok(Box<AppConfig>),
    StubWritten { path: String },
}

fn stub_config_json() -> serde_json::Value {
    serde_json::json!({
        "llm": {
            "providers": {
                "openrouter": { "apiKey": "" }
            },
            "routing": {
                "chat": {
                    "provider": "openrouter",
                    "model": "nvidia/nemotron-3-super-120b-a12b:free"
                },
                "memory_judge": {
                    "provider": "openrouter",
                    "model": "meta-llama/llama-3.1-8b-instruct:free"
                },
                "memory_extract": {
                    "provider": "openrouter",
                    "model": "meta-llama/llama-3.1-8b-instruct:free"
                },
                "general": {
                    "provider": "openrouter",
                    "model": "nvidia/nemotron-3-super-120b-a12b:free"
                }
            }
        },
        "database": {
            "path": null
        },
        "mcp": {
            "servers": {}
        },
        "skills": {
            "roots": []
        },
        "workflows": {
            "paths": [],
            "tickIntervalSecs": 60
        },
        "standingOrders": []
    })
}

fn env_key_name(provider: &str) -> String {
    format!("{}_API_KEY", provider.to_uppercase().replace('-', "_"))
}

pub fn load_config(paths: &RuntimePaths) -> Result<LoadConfigResult, ConfigError> {
    let raw = match std::fs::read_to_string(&paths.config) {
        Ok(content) => content,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let json = serde_json::to_string_pretty(&stub_config_json())
                .expect("stub config is always valid JSON");
            std::fs::write(&paths.config, format!("{}\n", json))?;
            return Ok(LoadConfigResult::StubWritten {
                path: paths.config.clone(),
            });
        }
        Err(e) => return Err(ConfigError::Io(e)),
    };

    let parsed: serde_json::Value =
        serde_json::from_str(&raw).map_err(|e| ConfigError::InvalidJson {
            path: paths.config.clone(),
            reason: e.to_string(),
        })?;

    let llm = load_llm_config(&parsed).map_err(|e| ConfigError::LlmConfig(e.to_string()))?;
    let workspace_root = parsed
        .get("workspaceRoot")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());

    let database: DatabaseConfig = parsed
        .get("database")
        .cloned()
        .map(serde_json::from_value)
        .transpose()
        .map_err(|e| ConfigError::InvalidJson {
            path: paths.config.clone(),
            reason: format!("database config: {e}"),
        })?
        .unwrap_or_default();

    let house: Vec<crate::house::types::HousePolicy> = parsed
        .get("house")
        .cloned()
        .map(serde_json::from_value)
        .transpose()
        .map_err(|e| ConfigError::InvalidJson {
            path: paths.config.clone(),
            reason: format!("house policies: {e}"),
        })?
        .unwrap_or_default();

    let mcp: McpConfig = parsed
        .get("mcp")
        .cloned()
        .map(serde_json::from_value)
        .transpose()
        .map_err(|e| ConfigError::InvalidJson {
            path: paths.config.clone(),
            reason: format!("mcp config: {e}"),
        })?
        .unwrap_or_default();

    let skills: SkillsConfig = parsed
        .get("skills")
        .cloned()
        .map(serde_json::from_value)
        .transpose()
        .map_err(|e| ConfigError::InvalidJson {
            path: paths.config.clone(),
            reason: format!("skills config: {e}"),
        })?
        .unwrap_or_default();

    let workflows: WorkflowsConfig = parsed
        .get("workflows")
        .cloned()
        .map(serde_json::from_value)
        .transpose()
        .map_err(|e| ConfigError::InvalidJson {
            path: paths.config.clone(),
            reason: format!("workflows config: {e}"),
        })?
        .unwrap_or_default();

    let standing_orders: Vec<serde_json::Value> = parsed
        .get("standingOrders")
        .cloned()
        .map(serde_json::from_value)
        .transpose()
        .map_err(|e| ConfigError::InvalidJson {
            path: paths.config.clone(),
            reason: format!("standingOrders config: {e}"),
        })?
        .unwrap_or_default();

    for task_type in REQUIRED_TASK_TYPES {
        let route = llm
            .routing
            .get(&task_type)
            .expect("load_llm_config validates required task types");
        let provider = &route.provider;
        let api_key = llm
            .providers
            .get(provider)
            .and_then(|p| p.api_key.as_ref())
            .map(|s| s.expose())
            .unwrap_or("");

        if api_key.is_empty() {
            let env_key = env_key_name(provider);
            if std::env::var(&env_key).is_err() {
                return Err(ConfigError::Validation(format!(
                    "missing API key for provider '{}' (used by routing.{:?}), \
                     set llm.providers.{}.apiKey in {} or export {}",
                    provider, task_type, provider, paths.config, env_key
                )));
            }
        }
    }

    Ok(LoadConfigResult::Ok(Box::new(AppConfig {
        llm,
        database,
        workspace_root,
        house,
        mcp,
        skills,
        workflows,
        standing_orders,
    })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::paths::RuntimePaths;

    #[test]
    fn stub_config_json_is_valid() {
        let stub = stub_config_json();
        let config: crate::llm::types::LlmConfig =
            serde_json::from_value(stub["llm"].clone()).unwrap();
        assert_eq!(config.routing.len(), 4);
        assert!(config.providers.contains_key("openrouter"));
    }

    #[test]
    fn env_key_name_transforms_provider() {
        assert_eq!(env_key_name("openrouter"), "OPENROUTER_API_KEY");
        assert_eq!(env_key_name("my-cool-provider"), "MY_COOL_PROVIDER_API_KEY");
    }

    #[test]
    fn load_config_reads_valid_file() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.json");
        let paths = RuntimePaths {
            config: config_path.to_string_lossy().to_string(),
            ..RuntimePaths::resolve(dir.path().to_string_lossy().as_ref())
        };

        let json = serde_json::json!({
            "llm": {
                "providers": { "testprov": { "apiKey": "sk-test" } },
                "routing": {
                    "chat": { "provider": "testprov", "model": "m1" },
                    "memory_judge": { "provider": "testprov", "model": "m2" },
                    "memory_extract": { "provider": "testprov", "model": "m3" },
                    "general": { "provider": "testprov", "model": "m4" }
                }
            }
        });
        std::fs::write(&config_path, serde_json::to_string(&json).unwrap()).unwrap();

        let result = load_config(&paths).unwrap();
        match result {
            LoadConfigResult::Ok(config) => {
                assert_eq!(config.llm.routing.len(), 4);
            }
            LoadConfigResult::StubWritten { .. } => panic!("expected Ok, got StubWritten"),
        }
    }

    #[test]
    fn load_config_writes_stub_when_missing() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.json");
        let paths = RuntimePaths {
            config: config_path.to_string_lossy().to_string(),
            ..RuntimePaths::resolve(dir.path().to_string_lossy().as_ref())
        };

        let result = load_config(&paths).unwrap();
        match result {
            LoadConfigResult::StubWritten { path } => {
                assert!(std::path::Path::new(&path).exists());
            }
            LoadConfigResult::Ok(_) => panic!("expected StubWritten, got Ok"),
        }
    }

    #[test]
    fn load_config_rejects_invalid_json() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.json");
        std::fs::write(&config_path, "not json!!!").unwrap();
        let paths = RuntimePaths {
            config: config_path.to_string_lossy().to_string(),
            ..RuntimePaths::resolve(dir.path().to_string_lossy().as_ref())
        };

        let err = load_config(&paths).unwrap_err();
        match err {
            ConfigError::InvalidJson { .. } => {}
            other => panic!("expected InvalidJson, got {:?}", other),
        }
    }

    #[test]
    fn load_config_rejects_missing_api_key() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.json");
        let paths = RuntimePaths {
            config: config_path.to_string_lossy().to_string(),
            ..RuntimePaths::resolve(dir.path().to_string_lossy().as_ref())
        };

        let json = serde_json::json!({
            "llm": {
                "providers": { "fakeprov": { "apiKey": "" } },
                "routing": {
                    "chat": { "provider": "fakeprov", "model": "m1" },
                    "memory_judge": { "provider": "fakeprov", "model": "m2" },
                    "memory_extract": { "provider": "fakeprov", "model": "m3" },
                    "general": { "provider": "fakeprov", "model": "m4" }
                }
            }
        });
        std::fs::write(&config_path, serde_json::to_string(&json).unwrap()).unwrap();

        let err = load_config(&paths).unwrap_err();
        match err {
            ConfigError::Validation(msg) => {
                assert!(msg.contains("fakeprov"));
            }
            other => panic!("expected Validation, got {:?}", other),
        }
    }
}
